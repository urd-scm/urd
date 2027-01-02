//! Every answer of the server carries the date of the environment's clock, not the
//! system's: in the simulation, the simulated time, so that two runs of a seed send the
//! same bytes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests"
)]

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use urd_env::sim::{SimBuilder, SimEnv};
use urd_env::{Env, Net};
use urdd::{Config, Options, Server, folder};

const SERVER: &str = "server";
const PORT: u16 = 7700;
const ADMIN_PORT: u16 = 7701;

/// The server, serving until the simulation ends.
async fn server(env: SimEnv) -> io::Result<()> {
    let dir = PathBuf::from("/data");
    folder::init(&env, &dir, &Config::default())
        .await
        .map_err(io::Error::other)?;
    let server = Server::open(env.clone(), &dir, Options::default())
        .await
        .map_err(io::Error::other)?;
    let listener = env.net().bind(PORT).await?;
    let admin = env.net().bind(ADMIN_PORT).await?;
    server
        .run(listener, admin, std::future::pending())
        .await
        .map_err(io::Error::other)
}

/// The head of the answer to `GET /healthz`, asked of the server of a simulation whose
/// clock starts at `epoch`.
fn health_at(epoch: SystemTime) -> String {
    let mut sim = SimBuilder::new(1).epoch(epoch).build();
    sim.host(SERVER, server).unwrap();
    let head = Arc::new(Mutex::new(String::new()));
    let kept = Arc::clone(&head);
    sim.client("client", move |env| async move {
        let mut stream = loop {
            match env.net().connect(SERVER, PORT).await {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(1)).await,
            }
        };
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nhost: server\r\n\r\n")
            .await?;
        let mut answer = Vec::new();
        while !answer.windows(4).any(|end| end == b"\r\n\r\n") {
            let mut bytes = [0; 512];
            let read = stream.read(&mut bytes).await?;
            assert!(read > 0, "the server closed the connection");
            answer.extend_from_slice(&bytes[..read]);
        }
        *kept.lock().unwrap() = String::from_utf8_lossy(&answer).into_owned();
        Ok(())
    })
    .unwrap();
    sim.run().unwrap();
    head.lock().unwrap().clone()
}

/// The value of the header `name` in the head `head`.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

#[test]
fn an_answer_is_dated_by_the_environment_s_clock() {
    // The server starts and answers within the first second of each.
    for (seconds, date) in [
        (784_111_777, "Sun, 06 Nov 1994 08:49:37 GMT"),
        (951_782_400, "Tue, 29 Feb 2000 00:00:00 GMT"),
        (1_767_225_599, "Wed, 31 Dec 2025 23:59:59 GMT"),
        (4_107_542_399, "Sun, 28 Feb 2100 23:59:59 GMT"),
        (4_107_542_400, "Mon, 01 Mar 2100 00:00:00 GMT"),
    ] {
        let head = health_at(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert_eq!(header(&head, "date"), Some(date), "{head}");
    }
}
