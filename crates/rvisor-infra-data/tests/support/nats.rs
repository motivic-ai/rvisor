//! Pure-std NATS Core + JetStream client shared by the comparator benches.

use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

const IO_BUF_CAP: usize = 256 * 1024;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

pub enum NatsFrame {
    Pong,
    Msg {
        reply_to: Option<String>,
        payload_len: usize,
    },
    HMsg {
        header_len: usize,
        total_len: usize,
    },
}

pub struct NatsClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    line_buf: String,
    payload_buf: Vec<u8>,
    next_sid: u64,
}

impl NatsClient {
    pub fn connect(addr: SocketAddr) -> Result<Self, String> {
        Self::connect_with_timeout(addr, SOCKET_TIMEOUT)
    }

    pub fn connect_with_timeout(addr: SocketAddr, timeout: Duration) -> Result<Self, String> {
        let stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("nats connect {addr}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let write_stream = stream
            .try_clone()
            .map_err(|e| format!("nats clone stream: {e}"))?;
        let mut client = Self {
            reader: BufReader::with_capacity(IO_BUF_CAP, stream),
            writer: BufWriter::with_capacity(IO_BUF_CAP, write_stream),
            line_buf: String::with_capacity(256),
            payload_buf: Vec::with_capacity(8192),
            next_sid: 1,
        };

        // Read initial INFO line.
        client.read_line_trimmed()?;
        if !client.line_buf.starts_with("INFO ") {
            return Err(format!(
                "nats expected INFO greeting, got {:?}",
                client.line_buf
            ));
        }

        client
            .writer
            .write_all(
                b"CONNECT {\"verbose\":false,\"pedantic\":false,\"headers\":true,\"no_responders\":true}\r\nPING\r\n",
            )
            .map_err(|e| format!("nats connect write: {e}"))?;
        client.flush()?;

        match client.read_frame()? {
            NatsFrame::Pong => Ok(client),
            _ => Err("nats expected PONG after CONNECT".into()),
        }
    }

    pub fn flush(&mut self) -> Result<(), String> {
        self.writer.flush().map_err(|e| format!("nats flush: {e}"))
    }

    fn read_line_trimmed(&mut self) -> Result<(), String> {
        self.line_buf.clear();
        let n = self
            .reader
            .read_line(&mut self.line_buf)
            .map_err(|e| format!("nats read line: {e}"))?;
        if n == 0 {
            return Err("nats unexpected EOF".into());
        }
        while self.line_buf.ends_with('\n') || self.line_buf.ends_with('\r') {
            self.line_buf.pop();
        }
        Ok(())
    }

    pub fn read_frame(&mut self) -> Result<NatsFrame, String> {
        loop {
            self.read_line_trimmed()?;
            if self.line_buf == "PING" {
                self.writer
                    .write_all(b"PONG\r\n")
                    .map_err(|e| format!("nats write PONG: {e}"))?;
                self.flush()?;
                continue;
            }
            if self.line_buf == "PONG" {
                return Ok(NatsFrame::Pong);
            }
            if self.line_buf == "+OK" || self.line_buf.starts_with("INFO ") {
                continue;
            }
            if self.line_buf.starts_with("-ERR") {
                return Err(format!("nats server error: {}", self.line_buf));
            }
            if self.line_buf.starts_with("MSG ") {
                // MSG <subject> <sid> [reply-to] <#bytes>
                let mut parts = self.line_buf.split_ascii_whitespace();
                let _cmd = parts.next();
                let _subj = parts.next();
                let _sid = parts.next();
                let fourth = parts.next().ok_or("nats malformed MSG (missing len)")?;
                let (reply_to, len_str) = match parts.next() {
                    Some(fifth) => (Some(fourth.to_owned()), fifth),
                    None => (None, fourth),
                };
                let payload_len: usize = len_str
                    .parse()
                    .map_err(|e| format!("nats MSG len parse `{len_str}`: {e}"))?;
                self.payload_buf.resize(payload_len + 2, 0);
                self.reader
                    .read_exact(&mut self.payload_buf[..payload_len + 2])
                    .map_err(|e| format!("nats read MSG payload: {e}"))?;
                return Ok(NatsFrame::Msg {
                    reply_to,
                    payload_len,
                });
            }
            if self.line_buf.starts_with("HMSG ") {
                // HMSG <subject> <sid> [reply-to] <#header-bytes> <#total-bytes>
                let parts: Vec<&str> = self.line_buf.split_ascii_whitespace().collect();
                if parts.len() != 5 && parts.len() != 6 {
                    return Err(format!("nats malformed HMSG: {}", self.line_buf));
                }
                let header_len: usize = parts[parts.len() - 2]
                    .parse()
                    .map_err(|e| format!("nats HMSG hdr len: {e}"))?;
                let total_len: usize = parts[parts.len() - 1]
                    .parse()
                    .map_err(|e| format!("nats HMSG total len: {e}"))?;
                self.payload_buf.resize(total_len + 2, 0);
                self.reader
                    .read_exact(&mut self.payload_buf[..total_len + 2])
                    .map_err(|e| format!("nats read HMSG payload: {e}"))?;
                return Ok(NatsFrame::HMsg {
                    header_len,
                    total_len,
                });
            }
            return Err(format!("nats unexpected frame line: {:?}", self.line_buf));
        }
    }

    pub fn payload(&self, len: usize) -> &[u8] {
        &self.payload_buf[..len]
    }

    pub fn ping_pong(&mut self) -> Result<(), String> {
        self.writer
            .write_all(b"PING\r\n")
            .map_err(|e| format!("nats write PING: {e}"))?;
        self.flush()?;
        match self.read_frame()? {
            NatsFrame::Pong => Ok(()),
            _ => Err("nats expected PONG".into()),
        }
    }

    pub fn sub(&mut self, subject: &str) -> Result<u64, String> {
        let sid = self.next_sid;
        self.next_sid += 1;
        write!(self.writer, "SUB {subject} {sid}\r\n")
            .map_err(|e| format!("nats write SUB: {e}"))?;
        Ok(sid)
    }

    pub fn unsub(&mut self, sid: u64) -> Result<(), String> {
        write!(self.writer, "UNSUB {sid}\r\n").map_err(|e| format!("nats write UNSUB: {e}"))
    }

    #[inline]
    pub fn write_pub_raw(
        &mut self,
        subject: &str,
        reply_to: Option<&str>,
        payload: &[u8],
    ) -> Result<(), String> {
        match reply_to {
            Some(r) => write!(self.writer, "PUB {subject} {r} {}\r\n", payload.len()),
            None => write!(self.writer, "PUB {subject} {}\r\n", payload.len()),
        }
        .map_err(|e| format!("nats write PUB hdr: {e}"))?;
        self.writer
            .write_all(payload)
            .map_err(|e| format!("nats write PUB body: {e}"))?;
        self.writer
            .write_all(b"\r\n")
            .map_err(|e| format!("nats write PUB crlf: {e}"))
    }

    pub fn js_request(&mut self, subject: &str, body: &[u8]) -> Result<String, String> {
        let inbox = format!("_INBOX.ctl.{}", self.next_sid);
        let sid = self.sub(&inbox)?;
        self.write_pub_raw(subject, Some(&inbox), body)?;
        self.flush()?;
        let resp = match self.read_frame()? {
            NatsFrame::Msg { payload_len, .. } => {
                String::from_utf8_lossy(self.payload(payload_len)).into_owned()
            }
            NatsFrame::HMsg {
                header_len,
                total_len,
            } => {
                let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                return Err(format!(
                    "nats JS request `{subject}` got HMSG (total={total_len}): {hdr}"
                ));
            }
            NatsFrame::Pong => {
                return Err(format!("nats JS request `{subject}` got unexpected PONG"));
            }
        };
        self.unsub(sid)?;
        self.flush()?;
        if resp.contains("\"error\"") {
            return Err(format!("nats JS API error on `{subject}`: {resp}"));
        }
        Ok(resp)
    }

    pub fn js_info_ready(&mut self) -> Result<(), String> {
        let _ = self.js_request("$JS.API.INFO", b"")?;
        Ok(())
    }

    pub fn js_create_stream(
        &mut self,
        name: &str,
        subject: &str,
        storage: &str,
        retention: &str,
        max_msgs: usize,
    ) -> Result<(), String> {
        let body = format!(
            "{{\"name\":\"{name}\",\"subjects\":[\"{subject}\"],\"storage\":\"{storage}\",\"retention\":\"{retention}\",\"max_msgs\":{max_msgs}}}"
        );
        let subj = format!("$JS.API.STREAM.CREATE.{name}");
        let _ = self.js_request(&subj, body.as_bytes())?;
        Ok(())
    }

    pub fn js_delete_stream(&mut self, name: &str) -> Result<(), String> {
        let subj = format!("$JS.API.STREAM.DELETE.{name}");
        let _ = self.js_request(&subj, b"")?;
        Ok(())
    }

    pub fn js_create_pull_consumer(
        &mut self,
        stream: &str,
        durable: &str,
        ack_policy: &str,
        max_ack_pending: usize,
    ) -> Result<(), String> {
        let body = format!(
            "{{\"stream_name\":\"{stream}\",\"durable_name\":\"{durable}\",\"config\":{{\"durable_name\":\"{durable}\",\"ack_policy\":\"{ack_policy}\",\"deliver_policy\":\"all\",\"ack_wait\":30000000000,\"max_ack_pending\":{max_ack_pending}}}}}"
        );
        let subj = format!("$JS.API.CONSUMER.CREATE.{stream}.{durable}");
        let _ = self.js_request(&subj, body.as_bytes())?;
        Ok(())
    }

    pub fn js_publish_batch(
        &mut self,
        subject: &str,
        ack_inbox: &str,
        payload: &[u8],
        batch: usize,
    ) -> Result<(), String> {
        for _ in 0..batch {
            self.write_pub_raw(subject, Some(ack_inbox), payload)?;
        }
        self.flush()?;
        for _ in 0..batch {
            match self.read_frame()? {
                NatsFrame::Msg { payload_len, .. } => {
                    let body = self.payload(payload_len);
                    if body.windows(7).any(|w| w == b"\"error\"") {
                        return Err(format!(
                            "nats JS publish ack error: {}",
                            String::from_utf8_lossy(body)
                        ));
                    }
                }
                NatsFrame::HMsg { header_len, .. } => {
                    let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                    return Err(format!("nats JS publish unexpected HMSG: {hdr}"));
                }
                NatsFrame::Pong => return Err("nats JS publish unexpected PONG".into()),
            }
        }
        Ok(())
    }

    pub fn js_pull_batch(
        &mut self,
        next_subject: &str,
        fetch_inbox: &str,
        req_json: &[u8],
        batch: usize,
        expected_payload_len: usize,
        ack_replies: Option<&mut Vec<String>>,
    ) -> Result<(), String> {
        self.write_pub_raw(next_subject, Some(fetch_inbox), req_json)?;
        self.flush()?;

        if let Some(replies) = ack_replies {
            replies.clear();
            for _ in 0..batch {
                match self.read_frame()? {
                    NatsFrame::Msg {
                        reply_to,
                        payload_len,
                    } => {
                        if payload_len != expected_payload_len {
                            return Err(format!(
                                "nats JS pull payload len mismatch: expected {expected_payload_len}, got {payload_len}"
                            ));
                        }
                        let r = reply_to.ok_or("nats JS pull missing ack reply subject")?;
                        replies.push(r);
                    }
                    NatsFrame::HMsg { header_len, .. } => {
                        let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                        return Err(format!("nats JS pull got HMSG: {hdr}"));
                    }
                    NatsFrame::Pong => return Err("nats JS pull got unexpected PONG".into()),
                }
            }
            for r in replies.iter() {
                self.write_pub_raw(r, None, b"+ACK")?;
            }
            self.writer
                .write_all(b"PING\r\n")
                .map_err(|e| format!("nats write ack PING: {e}"))?;
            self.flush()?;
            match self.read_frame()? {
                NatsFrame::Pong => Ok(()),
                _ => Err("nats expected PONG after batch +ACK".into()),
            }
        } else {
            for _ in 0..batch {
                match self.read_frame()? {
                    NatsFrame::Msg { payload_len, .. } => {
                        if payload_len != expected_payload_len {
                            return Err(format!(
                                "nats JS pull payload len mismatch: expected {expected_payload_len}, got {payload_len}"
                            ));
                        }
                    }
                    NatsFrame::HMsg { header_len, .. } => {
                        let hdr = String::from_utf8_lossy(&self.payload_buf[..header_len]);
                        return Err(format!("nats JS pull got HMSG: {hdr}"));
                    }
                    NatsFrame::Pong => return Err("nats JS pull got unexpected PONG".into()),
                }
            }
            Ok(())
        }
    }
}
