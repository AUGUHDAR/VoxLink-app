use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub(crate) struct MockResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
}

pub(crate) struct MockServer {
    pub url: String,
    requests: mpsc::Receiver<String>,
    _worker: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    pub fn start(responses: Vec<MockResponse>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, requests) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut responses = responses.into_iter();
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut raw = Vec::new();
                        let mut buffer = [0_u8; 4096];
                        let header_end = loop {
                            let count = stream.read(&mut buffer).unwrap();
                            assert!(count > 0, "request ended before headers");
                            raw.extend_from_slice(&buffer[..count]);
                            if let Some(index) =
                                raw.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                break index + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&raw[..header_end]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_length {
                            let count = stream.read(&mut buffer).unwrap();
                            assert!(count > 0, "request ended before body");
                            raw.extend_from_slice(&buffer[..count]);
                        }
                        tx.send(String::from_utf8_lossy(&raw).into_owned()).unwrap();
                        let Some(response) = responses.next() else {
                            let _ = stream.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            continue;
                        };
                        let reason = match response.status {
                            200 => "OK",
                            404 => "Not Found",
                            429 => "Too Many Requests",
                            500 => "Internal Server Error",
                            _ => "Error",
                        };
                        write!(
                            stream,
                            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response.status,
                            reason,
                            response.content_type,
                            response.body.len()
                        ).unwrap();
                        stream.write_all(&response.body).unwrap();
                        stream.flush().unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock accept failed: {error}"),
                }
            }
        });
        Self {
            url,
            requests,
            _worker: Some(worker),
        }
    }

    pub fn next_request(&self) -> String {
        self.requests.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}
