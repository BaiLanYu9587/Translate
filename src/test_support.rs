use crate::api::{Protocol, ProviderConfig};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub(crate) fn provider_config(
    protocol: Protocol,
    url: String,
    name: &str,
    model: &str,
) -> ProviderConfig {
    ProviderConfig {
        name: name.into(),
        protocol,
        model: model.into(),
        base_url: Some(url),
        api_key: None,
        key_env: None,
        params: Default::default(),
        credential_name: None,
    }
}

pub(crate) fn diagnostic_service(url: String, name: &str) -> ProviderConfig {
    provider_config(Protocol::OpenAi, url, name, "diagnostic-test")
}

pub(crate) struct CapturedRequest {
    pub(crate) line: String,
    pub(crate) headers: String,
    pub(crate) body: Value,
}

fn accept(listener: &TcpListener) -> Result<TcpStream> {
    const TIMEOUT: Duration = Duration::from_secs(3);
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + TIMEOUT;
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                ensure!(Instant::now() < deadline, "未收到 HTTP 请求");
                thread::sleep(Duration::from_millis(1));
            }
            Err(err) => return Err(err.into()),
        }
    };
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(stream)
}

fn capture(listener: &TcpListener) -> Result<(TcpStream, CapturedRequest)> {
    let mut stream = accept(listener)?;
    let mut request = Vec::new();
    let header_end = loop {
        let mut buffer = [0; 1024];
        let count = stream.read(&mut buffer)?;
        ensure!(count > 0, "HTTP 请求未完成");
        request.extend_from_slice(&buffer[..count]);
        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
        ensure!(request.len() < 64 * 1024, "HTTP 请求头过长");
    };
    let headers = std::str::from_utf8(&request[..header_end])?;
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length").then(|| value.trim())
        })
        .context("HTTP 请求缺少 Content-Length")?
        .parse::<usize>()?;
    ensure!(length <= 16 * 1024 * 1024, "HTTP 请求体过长");
    let line = headers.lines().next().context("HTTP 请求行缺失")?.to_owned();
    let headers = headers.to_ascii_lowercase();
    let received = request.len();
    if received < header_end + length {
        request.resize(header_end + length, 0);
        stream.read_exact(&mut request[received..])?;
    }
    let body = serde_json::from_slice(&request[header_end..header_end + length])?;
    Ok((stream, CapturedRequest { line, headers, body }))
}

pub(crate) fn request(listener: &TcpListener) -> Result<TcpStream> {
    let (stream, _) = capture(listener)?;
    Ok(stream)
}

pub(crate) fn assert_closed(stream: &mut TcpStream) -> Result<()> {
    let mut byte = [0];
    match stream.read(&mut byte) {
        Ok(0) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            Ok(())
        }
        result => bail!("诊断取消后连接未关闭：{result:?}"),
    }
}

pub(crate) fn serve(
    status: u16,
    extra_headers: &str,
    body: String,
) -> (String, mpsc::Receiver<CapturedRequest>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let extra_headers = extra_headers.to_owned();
    let worker = thread::spawn(move || {
        let (mut stream, captured) = capture(&listener).unwrap();
        sender.send(captured).unwrap();
        let _ = write!(
            stream,
            "HTTP/1.1 {status} Result\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        );
    });
    (url, receiver, worker)
}
