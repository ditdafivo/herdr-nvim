//! The worker's public process boundary: protocol errors, binary transfer,
//! and nvim callbacks without a desktop process on the target.
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Output, Stdio},
};

struct Worker(PathBuf);
impl Worker {
    fn new() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("hn-remote-{}-{nanos}", std::process::id()));
        fs::create_dir_all(dir.join("runtime")).unwrap();
        Self(dir)
    }
    fn run(&self, args: &[&str], input: Option<Value>) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_herdr-nvim"))
            .args(["--remote-worker"])
            .arg(self.0.join("runtime"))
            .args(args)
            .env("HERDR_TAB_ID", "sp:tb")
            .env("HERDR_NVIM_CONFIG", self.0.join("config.toml"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(value) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(value.to_string().as_bytes())
                .unwrap();
        } else {
            drop(child.stdin.take());
        }
        child.wait_with_output().unwrap()
    }
    fn json(&self, op: &str, input: Option<Value>) -> Value {
        let out = self.run(&["app-remote", op], input);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn worker_requires_the_matching_protocol_and_forwards_settings() {
    let worker = Worker::new();
    assert_eq!(worker.json("hello", None)["protocol"], 1);
    let bad = worker.run(
        &["app-remote", "run"],
        Some(json!({"protocol":999,"args":["app-config"]})),
    );
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("incompatible"));
    fs::write(
        worker.0.join("config.toml"),
        "[app]\ntree = \"native\"\ntree_key = \"old\"\n",
    )
    .unwrap();
    worker.json(
        "settings",
        Some(json!({"tree":"nvim","tree_key":"new","position":"bottom"})),
    );
    let reply = worker.json("run", Some(json!({"protocol":1,"args":["app-config"]})));
    assert_eq!(reply["code"], 0);
    let config: Value = serde_json::from_str(reply["stdout"].as_str().unwrap()).unwrap();
    assert_eq!(config["tree"], "nvim");
    assert_eq!(config["tree_key"], "new");
    assert_eq!(config["beside"], "down");
}

#[test]
fn binary_chunks_are_bounded_and_exact_even_with_nuls() {
    let worker = Worker::new();
    let file = worker.0.join("image with spaces.bin");
    let bytes: Vec<u8> = (0..1_100_000).map(|i| (i % 251) as u8).collect();
    fs::write(&file, &bytes).unwrap();
    let out = worker.run(
        &[
            "app-remote",
            "chunk",
            file.to_str().unwrap(),
            "524288",
            "524288",
        ],
        None,
    );
    assert!(out.status.success());
    assert_eq!(out.stdout, bytes[524288..1048576]);
    let too_large = worker.run(
        &[
            "app-remote",
            "chunk",
            file.to_str().unwrap(),
            "0",
            "8388609",
        ],
        None,
    );
    assert!(!too_large.status.success());
    assert_eq!(
        worker.json("stat", Some(json!({"path":file})))["size"],
        bytes.len()
    );
}

#[test]
fn a_tree_key_is_queued_without_a_desktop_and_removed_only_on_ack() {
    let worker = Worker::new();
    assert!(worker
        .run(&["app-reveal", "--toggle"], None)
        .status
        .success());
    let pending = worker.json("poll", Some(json!({})));
    assert_eq!(pending.as_array().unwrap().len(), 1);
    assert_eq!(pending[0]["command"], "herdr-nvim.toggle:tb");
    assert_eq!(pending[0]["no_reply"], true);
    assert_eq!(worker.json("poll", Some(json!({}))), pending);
    worker.json(
        "reply",
        Some(json!({"id":pending[0]["id"],"reply":{"result":null},"no_reply":true})),
    );
    assert_eq!(worker.json("poll", Some(json!({}))), json!([]));
    let bad = worker.run(
        &["app-remote", "reply"],
        Some(json!({"id":"../../outside","reply":{}})),
    );
    assert!(!bad.status.success());
}
