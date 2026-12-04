use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use super::config::ParsedApiUrl;
use super::server::{ServerState, send_response};
use super::{MAX_HEADER_COUNT, contains_ascii_ci, has_control_chars, trim_crlf};

const MAX_UPSTREAM_HEADER_LINE_BYTES: usize = 16 * 1024;
const MAX_UPSTREAM_HEADER_BYTES: usize = 64 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_INITIAL_BODY_ALLOC: usize = 64 * 1024;

pub(super) fn is_valid_api_path(raw_path: &str, decoded_path: &str) -> bool {
    if decoded_path.contains('\\') {
        return false;
    }
    if contains_ascii_ci(raw_path, "%2f")
        || contains_ascii_ci(decoded_path, "%2f")
        || contains_ascii_ci(raw_path, "%5c")
        || contains_ascii_ci(decoded_path, "%5c")
    {
        return false;
    }
    if decoded_path.split('/').any(|seg| seg == "." || seg == "..") {
        return false;
    }
    true
}

enum ProxyError {
    Redirect,
    TooLarge,
    Timeout,
    BadGateway,
}

pub(super) fn handle_proxy_api(
    client_stream: &TcpStream,
    state: &ServerState,
    decoded_path: &str,
    query: &str,
    head_only: bool,
) {
    match execute_proxy_request(state, decoded_path, query, head_only) {
        Ok((status, content_type, body)) => {
            let _ = send_response(
                client_stream,
                status,
                &content_type,
                &body,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::Redirect) => {
            let _ = send_response(
                client_stream,
                502,
                "application/json",
                br#"{"error":"upstream_redirect"}"#,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::TooLarge) => {
            let _ = send_response(
                client_stream,
                502,
                "application/json",
                br#"{"error":"upstream_too_large"}"#,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::Timeout) => {
            let _ = send_response(
                client_stream,
                504,
                "application/json",
                br#"{"error":"upstream_timeout"}"#,
                head_only,
                &[],
                true,
            );
        }
        Err(ProxyError::BadGateway) => {
            let _ = send_response(
                client_stream,
                502,
                "application/json",
                br#"{"error":"bad_gateway","message":"upstream API request failed"}"#,
                head_only,
                &[],
                true,
            );
        }
    }
}

fn execute_proxy_request(
    state: &ServerState,
    decoded_path: &str,
    query: &str,
    head_only: bool,
) -> Result<(u16, String, Vec<u8>), ProxyError> {
    let deadline = Instant::now() + state.upstream_deadline;
    let safe_path = percent_encode_path(decoded_path);
    let mut target_path =
        String::with_capacity(state.upstream.base_path.len() + safe_path.len() + query.len() + 1);
    target_path.push_str(&state.upstream.base_path);
    target_path.push_str(&safe_path);
    if !query.is_empty() {
        target_path.push('?');
        target_path.push_str(query);
    }

    let mut upstream_stream = connect_upstream(&state.upstream, deadline)?;
    let _ = upstream_stream.set_nodelay(true);

    let method = if head_only { "HEAD" } else { "GET" };
    let mut req_buf = String::with_capacity(256 + target_path.len());
    req_buf.push_str(method);
    req_buf.push(' ');
    req_buf.push_str(&target_path);
    req_buf.push_str(" HTTP/1.1\r\nHost: ");
    req_buf.push_str(&state.upstream.host_header);
    req_buf.push_str("\r\nAccept: application/json\r\nConnection: close\r\n");
    if let Some(ref key) = state.api_key {
        req_buf.push_str("Authorization: Bearer ");
        req_buf.push_str(key);
        req_buf.push_str("\r\n");
    }
    req_buf.push_str("\r\n");

    let rem = remaining_timeout(deadline)?;
    upstream_stream
        .set_write_timeout(Some(rem))
        .map_err(|_| ProxyError::BadGateway)?;
    upstream_stream
        .write_all(req_buf.as_bytes())
        .map_err(map_upstream_io_err)?;
    upstream_stream.flush().map_err(map_upstream_io_err)?;

    let mut reader = BufReader::with_capacity(8 * 1024, upstream_stream);
    let (status, headers) = read_upstream_head(&mut reader, deadline)?;

    if (300..=399).contains(&status) {
        return Err(ProxyError::Redirect);
    }

    let content_type = sanitize_content_type(
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
            .map(|(_, v)| v.as_str()),
    );

    let mut is_chunked = false;
    let mut has_transfer_encoding = false;
    let mut content_length: Option<usize> = None;

    for (name, value) in &headers {
        if name.eq_ignore_ascii_case("transfer-encoding") {
            if has_transfer_encoding {
                return Err(ProxyError::BadGateway);
            }
            has_transfer_encoding = true;
            let codings: Vec<&str> = value
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if codings.len() == 1 && codings[0].eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return Err(ProxyError::BadGateway);
            }
        } else if name.eq_ignore_ascii_case("content-length") {
            let trimmed = value.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ProxyError::BadGateway);
            }
            let parsed = trimmed
                .parse::<usize>()
                .map_err(|_| ProxyError::BadGateway)?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(ProxyError::BadGateway);
            }
            content_length = Some(parsed);
        }
    }

    let mut body = if head_only || (100..200).contains(&status) || status == 204 || status == 304 {
        Vec::new()
    } else if is_chunked {
        read_upstream_chunked(&mut reader, state.max_upstream_bytes, deadline)?
    } else if let Some(len) = content_length {
        if len > state.max_upstream_bytes {
            return Err(ProxyError::TooLarge);
        }
        read_upstream_exact(&mut reader, len, deadline)?
    } else {
        read_upstream_to_eof(&mut reader, state.max_upstream_bytes, deadline)?
    };

    if let Some(ref key) = state.api_key
        && !key.is_empty()
        && !body.is_empty()
    {
        body = replace_bytes(&body, key.as_bytes(), b"[redacted]");
    }

    Ok((status, content_type, body))
}

fn connect_upstream(upstream: &ParsedApiUrl, deadline: Instant) -> Result<TcpStream, ProxyError> {
    if let Some(addr) = upstream.direct_addr {
        let rem = remaining_timeout(deadline)?;
        return TcpStream::connect_timeout(&addr, rem).map_err(map_upstream_io_err);
    }

    let addrs: Vec<SocketAddr> = (upstream.host.as_str(), upstream.port)
        .to_socket_addrs()
        .map_err(map_upstream_io_err)?
        .collect();
    if addrs.is_empty() {
        return Err(ProxyError::BadGateway);
    }
    let mut last_err = ProxyError::BadGateway;
    for addr in addrs {
        let rem = remaining_timeout(deadline)?;
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = map_upstream_io_err(e),
        }
    }
    Err(last_err)
}

fn remaining_timeout(deadline: Instant) -> Result<Duration, ProxyError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(ProxyError::Timeout);
    }
    Ok(deadline.saturating_duration_since(now))
}

fn map_upstream_io_err(err: io::Error) -> ProxyError {
    if matches!(
        err.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    ) {
        ProxyError::Timeout
    } else {
        ProxyError::BadGateway
    }
}

fn read_upstream_line(
    reader: &mut BufReader<TcpStream>,
    out: &mut Vec<u8>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<usize, ProxyError> {
    out.clear();
    let mut read_total = 0usize;
    loop {
        let rem = remaining_timeout(deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(rem))
            .map_err(|_| ProxyError::BadGateway)?;
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_upstream_io_err(e)),
        };
        if buf.is_empty() {
            return Ok(read_total);
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if read_total + take > max_bytes {
                return Err(ProxyError::BadGateway);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            read_total += take;
            return Ok(read_total);
        }
        let take = buf.len();
        if read_total + take > max_bytes {
            return Err(ProxyError::BadGateway);
        }
        out.extend_from_slice(buf);
        reader.consume(take);
        read_total += take;
    }
}

fn read_upstream_head(
    reader: &mut BufReader<TcpStream>,
    deadline: Instant,
) -> Result<(u16, Vec<(String, String)>), ProxyError> {
    let mut line = Vec::with_capacity(256);
    let mut interim_count = 0usize;

    loop {
        let n = read_upstream_line(reader, &mut line, MAX_UPSTREAM_HEADER_LINE_BYTES, deadline)?;
        if n == 0 {
            return Err(ProxyError::BadGateway);
        }
        let status = parse_status_line(trim_crlf(&line))?;

        let mut headers = Vec::new();
        let mut total_bytes = n;
        loop {
            let hn =
                read_upstream_line(reader, &mut line, MAX_UPSTREAM_HEADER_LINE_BYTES, deadline)?;
            if hn == 0 {
                return Err(ProxyError::BadGateway);
            }
            total_bytes += hn;
            if total_bytes > MAX_UPSTREAM_HEADER_BYTES {
                return Err(ProxyError::BadGateway);
            }
            let trimmed = trim_crlf(&line);
            if trimmed.is_empty() {
                break;
            }
            if headers.len() >= MAX_HEADER_COUNT {
                return Err(ProxyError::BadGateway);
            }
            let s = std::str::from_utf8(trimmed).map_err(|_| ProxyError::BadGateway)?;
            let Some((name, value)) = s.split_once(':') else {
                return Err(ProxyError::BadGateway);
            };
            let name = name.trim();
            if name.is_empty() {
                return Err(ProxyError::BadGateway);
            }
            headers.push((name.to_owned(), value.trim().to_owned()));
        }

        if (100..200).contains(&status) && status != 101 {
            interim_count += 1;
            if interim_count > MAX_INTERIM_RESPONSES {
                return Err(ProxyError::BadGateway);
            }
            continue;
        }
        return Ok((status, headers));
    }
}

fn parse_status_line(line: &[u8]) -> Result<u16, ProxyError> {
    let s = std::str::from_utf8(line).map_err(|_| ProxyError::BadGateway)?;
    let mut parts = s.splitn(3, ' ');
    let version = parts.next().ok_or(ProxyError::BadGateway)?;
    let code_str = parts.next().ok_or(ProxyError::BadGateway)?;
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(ProxyError::BadGateway);
    }
    if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ProxyError::BadGateway);
    }
    let code = code_str
        .parse::<u16>()
        .map_err(|_| ProxyError::BadGateway)?;
    if !(100..=599).contains(&code) {
        return Err(ProxyError::BadGateway);
    }
    Ok(code)
}

fn read_upstream_exact(
    reader: &mut BufReader<TcpStream>,
    len: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = Vec::with_capacity(len.min(MAX_INITIAL_BODY_ALLOC));
    read_upstream_exact_into(reader, &mut out, len, deadline)?;
    Ok(out)
}

fn read_upstream_exact_into(
    reader: &mut BufReader<TcpStream>,
    out: &mut Vec<u8>,
    len: usize,
    deadline: Instant,
) -> Result<(), ProxyError> {
    let mut remaining = len;
    let mut scratch = [0u8; 8192];
    while remaining > 0 {
        let rem_time = remaining_timeout(deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(rem_time))
            .map_err(|_| ProxyError::BadGateway)?;
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]) {
            Ok(0) => return Err(ProxyError::BadGateway),
            Ok(n) => {
                out.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_upstream_io_err(e)),
        }
    }
    Ok(())
}

fn read_upstream_chunked(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = Vec::new();
    let mut line = Vec::with_capacity(128);

    loop {
        let n = read_upstream_line(reader, &mut line, MAX_UPSTREAM_HEADER_LINE_BYTES, deadline)?;
        if n == 0 {
            return Err(ProxyError::BadGateway);
        }
        let size_line =
            std::str::from_utf8(trim_crlf(&line)).map_err(|_| ProxyError::BadGateway)?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ProxyError::BadGateway);
        }
        let chunk_size = usize::from_str_radix(hex_part, 16).map_err(|_| ProxyError::BadGateway)?;

        if chunk_size == 0 {
            // Consume optional trailer lines until blank line.
            let mut trailer_bytes = 0usize;
            loop {
                let tn = read_upstream_line(
                    reader,
                    &mut line,
                    MAX_UPSTREAM_HEADER_LINE_BYTES,
                    deadline,
                )?;
                if tn == 0 {
                    return Err(ProxyError::BadGateway);
                }
                trailer_bytes += tn;
                if trailer_bytes > MAX_UPSTREAM_HEADER_BYTES {
                    return Err(ProxyError::BadGateway);
                }
                if trim_crlf(&line).is_empty() {
                    break;
                }
            }
            return Ok(out);
        }

        if out.len().saturating_add(chunk_size) > max_bytes {
            return Err(ProxyError::TooLarge);
        }
        read_upstream_exact_into(reader, &mut out, chunk_size, deadline)?;

        // Consume trailing CRLF (or LF) after chunk data.
        let tn = read_upstream_line(reader, &mut line, 4, deadline)?;
        if tn == 0 || !trim_crlf(&line).is_empty() {
            return Err(ProxyError::BadGateway);
        }
    }
}

fn read_upstream_to_eof(
    reader: &mut BufReader<TcpStream>,
    max_bytes: usize,
    deadline: Instant,
) -> Result<Vec<u8>, ProxyError> {
    let mut out = Vec::new();
    let mut scratch = [0u8; 8192];
    loop {
        let rem_time = remaining_timeout(deadline)?;
        reader
            .get_ref()
            .set_read_timeout(Some(rem_time))
            .map_err(|_| ProxyError::BadGateway)?;
        match reader.read(&mut scratch) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len().saturating_add(n) > max_bytes {
                    return Err(ProxyError::TooLarge);
                }
                out.extend_from_slice(&scratch[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(map_upstream_io_err(e)),
        }
    }
}

fn sanitize_content_type(raw: Option<&str>) -> String {
    match raw {
        Some(v) => {
            let trimmed = v.trim();
            if trimmed.is_empty() || has_control_chars(trimmed) {
                "application/json".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => "application/json".to_owned(),
    }
}

fn percent_encode_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b':'
                    | b'@'
                    | b'!'
                    | b'$'
                    | b'&'
                    | b'\''
                    | b'('
                    | b')'
                    | b'*'
                    | b'+'
                    | b','
                    | b';'
                    | b'='
                    | b'-'
                    | b'.'
                    | b'_'
                    | b'~'
            )
        {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn replace_bytes(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return haystack.to_vec();
    }
    let mut out = Vec::with_capacity(haystack.len());
    let mut i = 0;
    while i < haystack.len() {
        if i + needle.len() <= haystack.len() && &haystack[i..i + needle.len()] == needle {
            out.extend_from_slice(replacement);
            i += needle.len();
        } else {
            out.push(haystack[i]);
            i += 1;
        }
    }
    out
}
