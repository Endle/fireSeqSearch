//! Starts the real server program, as a user would: it launches both models, indexes the
//! notes, answers a search and picks from it, and takes the models down with it when it stops.
//!
//! `stand_in_llama_server.py` plays the models, so this needs Python 3 but no download, and
//! takes seconds. Whether real models work is for `live-llm.yml` to find out.
#![cfg(unix)]

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const PATIENCE: Duration = Duration::from_secs(60);

struct Server {
    program: Child,
    address: String,
    model_ports: [u16; 2],
    dir: tempfile::TempDir,
}

impl Server {
    fn start(notebook: &Path, flavour: &str, gpu: bool) -> Server {
        let dir = tempfile::tempdir().unwrap();
        // All three at once, so that they differ.
        let free: Vec<TcpListener> = (0..3).map(|_| TcpListener::bind("127.0.0.1:0").unwrap()).collect();
        let [port, embed, chat] = [0, 1, 2].map(|i: usize| free[i].local_addr().unwrap().port());
        drop(free);
        let model = dir.path().join("model.gguf");
        std::fs::write(&model, "").unwrap();
        let log = std::fs::File::create(dir.path().join("server.log")).unwrap();
        let address = format!("127.0.0.1:{port}");

        let mut program = Command::new(env!("CARGO_BIN_EXE_fire_seq_search_server"));
        program.arg("--notebook-path").arg(notebook).args(["--notebook", flavour, "--enable-journal-query"]);
        program.args(["--host", &address]).arg("--db-path").arg(dir.path().join("notes.sqlite"));
        program.arg("--llama-server-bin").arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stand_in_llama_server.py"));
        program.arg("--embed-model").arg(&model).args(["--embed-port", &embed.to_string()]);
        program.arg("--chat-model").arg(&model).args(["--chat-port", &chat.to_string()]);
        // Nothing of the user's: no cache, and no logs of a server that is running.
        program.env("HOME", dir.path()).env("TMPDIR", dir.path()).env_remove("XDG_RUNTIME_DIR").env("RUST_LOG", "info");
        if !gpu {
            program.env("STAND_IN_NO_GPU", "1");
        }
        let program = program.stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
        Server { program, address, model_ports: [embed, chat], dir }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("server.log")).unwrap()
    }

    async fn get(&self, path: &str) -> Option<Value> {
        reqwest::get(format!("http://{}{path}", self.address)).await.ok()?.json().await.ok()
    }

    async fn has_indexed(&mut self, notes: u64) {
        let start = Instant::now();
        loop {
            if let Some(status) = self.program.try_wait().unwrap() {
                panic!("the server stopped with {status}:\n{}", self.log());
            }
            let info = self.get("/server_info").await.unwrap_or_default();
            if info["indexer"]["in_flight"] == false && info["indexer"]["indexed_notes"] == notes {
                return;
            }
            assert!(start.elapsed() < PATIENCE, "not ready, the last answer was {info}:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// As with Ctrl-C or `kill`. The models have to be gone as well, or the next start finds their ports taken.
    fn stop(&mut self) {
        signal(self.program.id());
        let start = Instant::now();
        let busy = |port: &u16| TcpStream::connect(("127.0.0.1", *port)).is_ok();
        while self.program.try_wait().unwrap().is_none() || self.model_ports.iter().any(busy) {
            assert!(start.elapsed() < PATIENCE, "the server or a model is still running:\n{}", self.log());
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Drop for Server {
    /// After a failed test. A plain `Child::kill` would leave the models running.
    fn drop(&mut self) {
        if let Ok(None) = self.program.try_wait() {
            signal(self.program.id());
            let _ = self.program.wait();
        }
    }
}

fn signal(pid: u32) {
    Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap();
}

#[tokio::test]
async fn an_obsidian_vault_is_indexed_and_answers() {
    let vault = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/astro-wiki-lite").canonicalize().unwrap();
    let mut server = Server::start(&vault, "obsidian", true);
    server.has_indexed(2).await;

    let hits = server.get("/query/inelastic%20scattering%20of%20a%20photon").await.unwrap();
    assert_eq!(hits[0]["title"], "Compton Scattering", "{hits}");
    let uri = hits[0]["logseq_uri"].as_str().unwrap();
    assert!(uri.ends_with("vault=astro-wiki-lite&file=E.%20ISM%20%26%20Emission%2FCompton%20Scattering"), "{uri}");

    // The chat model picks by number, and its stand-in always says 1.
    let pick = reqwest::Client::new().post(format!("http://{}/pick", server.address));
    let picks: Value = pick.json(&json!({"question": "inelastic scattering of a photon"})).send().await.unwrap().json().await.unwrap();
    assert_eq!(picks["yes"][0]["title"], "Compton Scattering", "{picks}");
    server.stop();
}

#[tokio::test]
async fn a_logseq_notebook_works_without_a_gpu() {
    let notebook = tempfile::tempdir().unwrap();
    for (file, text) in [
        ("pages/Green tea.md", "- Steep it for two minutes at 70 degrees\n- It turns bitter with boiling water"),
        ("journals/2026_01_02.md", "- Planted tomatoes on the balcony, the seeds came from a neighbour"),
    ] {
        let path = notebook.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let mut server = Server::start(notebook.path(), "logseq", false);
    server.has_indexed(2).await;
    assert_eq!(server.log().matches("falling back to CPU").count(), 2, "{}", server.log());

    let hits = server.get("/query/bitter%20with%20boiling%20water").await.unwrap();
    assert_eq!(hits[0]["title"], "Green tea", "{hits}");
    assert!(hits[0]["logseq_uri"].as_str().unwrap().ends_with("page=Green+tea"), "{hits}");

    // A topic of the user, which needs no list of topics.
    assert_eq!(server.get("/kb/topics").await, Some(Value::Null));
    let post = async |path: &str, body: Value| {
        reqwest::Client::new().post(format!("http://{}{path}", server.address)).json(&body).send().await.unwrap()
    };
    let too_few: Value = post("/kb/terms", json!({"name": "tea"})).await.json().await.unwrap();
    assert_eq!(too_few, Value::Null);
    for (name, word) in [("../x", "tea"), ("Topic", "tea"), ("Drinks", "coffee")] {
        assert_eq!(post("/kb/topics", json!({"name": name, "words": [word]})).await.status(), 400, "{name}: {word}");
    }
    assert!(!notebook.path().join("pages/fireSeqSearchKnowledgeBase%2FMy topics.md").exists());
    assert_eq!(post("/kb/topics", json!({"name": "Drinks", "words": ["tea"]})).await.status(), 202);
    let own = std::fs::read_to_string(notebook.path().join("pages/fireSeqSearchKnowledgeBase%2FMy topics.md")).unwrap();
    assert!(own.ends_with("- Drinks: tea\n"), "{own}");
    let topics = server.get("/kb/topics").await.unwrap();
    assert_eq!((&topics[0]["name"], &topics[0]["notes"], &topics[0]["words"]), (&json!("Drinks"), &json!(1), &json!(["tea"])), "{topics}");
    assert_eq!(server.get("/kb/topics/Drinks").await.unwrap()["list"][0]["title"], "Green tea");
    server.stop();
}
