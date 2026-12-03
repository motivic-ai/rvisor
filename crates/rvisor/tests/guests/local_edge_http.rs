#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;

fn main() -> std::io::Result<()> {
    let listener = TcpListener::bind("[::]:0")?;
    println!("port={}", listener.local_addr()?.port());
    for stream in listener.incoming() {
        let mut stream = stream?;
        let mut request = String::new();
        let mut reader = BufReader::new(&stream);
        reader.read_line(&mut request)?;
        for line in reader.lines() {
            if line?.is_empty() {
                break;
            }
        }
        let body = format!("sandbox received {}", request.trim_end());
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
    }
    Ok(())
}
