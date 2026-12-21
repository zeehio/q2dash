use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use dash_q2_adapter::parse_dashboard;
use dash_semantics::validate;
use serde_json::{Value, json};

const INIT_SQL: &str = r#"
CREATE TABLE fct_orders (week TEXT, region TEXT, category TEXT, order_id TEXT, revenue REAL);
INSERT INTO fct_orders VALUES
  ('2026-01-05','North','A','o1',100),
  ('2026-01-05','North','B','o2',50),
  ('2026-01-12','North','A','o3',200),
  ('2026-01-12','South','A','o4',75),
  ('2026-01-19','South','B','o5',125);
"#;

struct Worker {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl Worker {
    fn start(app_dir: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dash-shiny-worker"))
            .arg("--dashboard")
            .arg(app_dir.join("dashboard.json"))
            .arg("--init-sql")
            .arg(app_dir.join("init.sql"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn worker");
        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn request(&mut self, request: Value) -> Value {
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|err| panic!("bad response {line:?}: {err}"))
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn worker_protocol_handles_metadata_events_and_fragments() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = std::fs::read_to_string(root.join("examples/retail.qmd")).unwrap();
    let dashboard = parse_dashboard(&source).expect("qmd parses");
    let report = validate(&dashboard);
    assert!(
        report.is_valid(),
        "invalid dashboard: {:#?}",
        report.diagnostics
    );

    let temp = std::env::temp_dir().join(format!(
        "q2-dash-worker-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).unwrap();
    std::fs::write(
        temp.join("dashboard.json"),
        serde_json::to_string(&dashboard).unwrap(),
    )
    .unwrap();
    std::fs::write(temp.join("init.sql"), INIT_SQL).unwrap();

    let mut worker = Worker::start(&temp);

    let meta = worker.request(json!({"op": "metadata"}));
    assert_eq!(meta["ok"], true, "metadata: {meta}");
    assert_eq!(meta["title"], "Retail");
    let choices = meta["params"]["region"]["choices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(choices.contains(&"North") && choices.contains(&"South") && choices.contains(&"all"));
    assert_eq!(meta["params"]["region"]["kind"], "select");

    let initial = worker.request(json!({"op": "render"}));
    assert_eq!(initial["ok"], true);
    let html = initial["html"].as_str().unwrap();
    assert!(html.contains("$550"), "initial html: {html}");
    assert!(!html.contains("<!DOCTYPE"), "fragment only: {html}");
    assert!(!html.contains("data-param=\"region\""), "sidebar omitted");

    let event = worker.request(json!({
        "op": "event",
        "event": {"type": "set_param", "name": "region", "value": "South"}
    }));
    assert_eq!(event["ok"], true, "event: {event}");
    let south = worker.request(json!({"op": "render"}));
    let html = south["html"].as_str().unwrap();
    assert!(html.contains("$200"), "south html: {html}");
    assert!(
        !html.contains(">300<"),
        "north total should be filtered: {html}"
    );

    assert_eq!(
        worker.request(json!({
            "op": "event",
            "event": {"type": "set_param", "name": "region", "value": "all"}
        }))["ok"],
        true
    );
    assert_eq!(
        worker.request(json!({
            "op": "event",
            "event": {
                "type": "set_selection",
                "name": "region_pick",
                "columns": ["region"],
                "rows": [["North"]]
            }
        }))["ok"],
        true
    );
    let north = worker.request(json!({"op": "render"}));
    let html = north["html"].as_str().unwrap();
    assert!(html.contains("$350"), "north selection html: {html}");
    assert!(html.contains(">300<"), "north total present: {html}");
    assert!(!html.contains(">75<"), "south row filtered: {html}");

    assert_eq!(
        worker.request(json!({
            "op": "event",
            "event": {"type": "clear_selections"}
        }))["ok"],
        true
    );
    let cleared = worker.request(json!({"op": "render"}));
    let html = cleared["html"].as_str().unwrap();
    assert!(html.contains("$550"), "cleared html: {html}");
    assert!(html.contains(">75<"), "south row restored: {html}");

    let unknown = worker.request(json!({"op": "nope"}));
    assert_eq!(unknown["ok"], false);

    let _ = std::fs::remove_dir_all(&temp);
}
