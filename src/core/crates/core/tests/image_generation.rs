//! Image generation through the core binary: the real PNG validator, a core
//! that dies around the publication, and requests that cannot take its codes.

mod common;

use common::{Core, Launch, Line, TempDir, confined_env, eventually, fake_override, hooks, run_id};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(60);

/// A gray PNG whose raster is stored uncompressed, so it is as large as its pixels.
fn png(width: u32, height: u32) -> Vec<u8> {
    fn chunk(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut crc = flate2::Crc::new();
        crc.update(name);
        crc.update(payload);
        let length = u32::try_from(payload.len()).unwrap().to_be_bytes();
        [&length[..], name, payload, &crc.sum().to_be_bytes()].concat()
    }
    let header = [&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 0, 0, 0, 0]].concat();
    let mut raster = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
    let row = vec![0; width as usize + 1];
    for _ in 0..height {
        std::io::Write::write_all(&mut raster, &row).unwrap();
    }
    [b"\x89PNG\r\n\x1a\n".to_vec(), chunk(b"IHDR", &header), chunk(b"IDAT", &raster.finish().unwrap()),
        chunk(b"IEND", b"")].concat()
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bits = chunk.iter().enumerate()
            .fold(0_u32, |bits, (index, byte)| bits | u32::from(*byte) << (16 - 8 * index));
        for index in 0..4 {
            text.push(if index <= chunk.len() {
                TABLE[(bits >> (18 - 6 * index) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    text
}

fn conformance_case(name: &str) -> Value {
    let path = common::repository().join(format!("protocol/conformance/cases/errors/{name}.json"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

/// The App Server script of the conformance case, answering with `result`.
fn image_server(result: Value) -> Value {
    let mut fake = conformance_case("native_tools_codex_image_open")["fake"]["codex"].clone();
    for step in fake["session"]["script"].as_array_mut().unwrap() {
        if step["send"]["params"]["item"]["type"] == "imageGeneration" {
            let mut send = step["send"].clone();
            send["params"]["item"]["result"] = result.clone();
            // Only an `emit` step expands repeated text.
            *step = json!({"emit":send});
        }
    }
    fake
}

struct Run {
    root: TempDir,
    core: Core,
}

impl Run {
    /// `frame` adds request fields; `{artifacts}` names the destination.
    fn start(scenario: &Value, mut frame: Value, hook_env: &[(&str, &str)]) -> Self {
        let root = TempDir::new("image");
        if frame["artifact_dir"] == "{artifacts}" {
            frame["artifact_dir"] = json!(root.path.join("artifacts").to_string_lossy());
        }
        let workspace = root.path.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(root.path.join("artifacts")).unwrap();
        let mut env = confined_env(&root.path, None, &[]);
        env.extend(hook_env.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())));
        let mut core = Core::start(Launch { env, native_env: Vec::new(), gate: None, inherit: None });
        core.hello();
        let mut request = json!({
            "type":"run", "run_id":run_id(), "provider":"codex", "cwd":workspace.to_string_lossy(),
            "prompt":"Synthetic task input.", "permissions":"prompt_only", "deadline_seconds":50.0,
            "executable":fake_override(&root.path, "codex", scenario),
        });
        request.as_object_mut().unwrap().extend(frame.as_object().unwrap().clone());
        core.send(&request);
        Self { root, core }
    }

    fn generating(result: Value, hook_env: &[(&str, &str)]) -> Self {
        Self::start(&image_server(result), json!({
            "native_tools":["image_generation"], "artifact_dir":"{artifacts}",
        }), hook_env)
    }

    fn destination(&self) -> PathBuf {
        self.root.path.join("artifacts")
    }

    fn result(&self) -> Value {
        loop {
            match self.core.next_line(PATIENCE) {
                Some(Line::Frame(frame)) if frame["type"] == "finished" => return frame["result"].clone(),
                Some(Line::Frame(_)) => {}
                other => panic!("no result: {other:?}"),
            }
        }
    }

    fn entries(&self) -> Vec<String> {
        std::fs::read_dir(self.destination()).unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
    }
}

#[test]
fn a_large_image_passes_the_validator_and_is_published_unchanged() {
    // A fake scenario is at most 4 MiB.
    let image = png(1700, 1600);
    assert!(image.len() > 2 * 1024 * 1024);
    let run = Run::generating(json!(base64(&image)), &[]);
    let result = run.result();
    assert_eq!(result["status"], "succeeded", "{result}");
    let path = result["artifacts"][0]["path"].as_str().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), image);
}

/// The next image is made from the last one, content credentials included.
#[test]
fn a_published_image_is_taken_as_the_template_of_the_next_run() {
    let case = conformance_case("native_tools_codex_image_template");
    let first = Run::generating(case["request"]["images"][0]["data"].clone(), &[]);
    let result = first.result();
    let published = std::fs::read(result["artifacts"][0]["path"].as_str().unwrap()).unwrap();
    assert!(published.windows(4).any(|name| name == b"caBX"));

    // The case expects the file without that chunk in `thread/inject_items`.
    let next = Run::start(&case["fake"]["codex"], json!({
        "native_tools":["image_generation"], "artifact_dir":"{artifacts}",
        "images":[{"data":base64(&published)}],
    }), &[]);
    let result = next.result();
    assert_eq!(result["status"], "succeeded", "{result}");
}

#[test]
fn a_malformed_image_publishes_nothing() {
    let mut cut = png(8, 8);
    cut.truncate(cut.len() - 7);
    let mut wrong_crc = png(8, 8);
    let last = wrong_crc.len() - 13;
    wrong_crc[last] ^= 1;
    for (name, result) in [("wrong CRC", json!(base64(&wrong_crc))), ("cut file", json!(base64(&cut))),
        ("not a PNG", json!(base64(b"GIF89a synthetic")))]
    {
        let run = Run::generating(result, &[]);
        let result = run.result();
        assert_eq!(result["error"]["reason"], "invalid_image", "{name}: {result}");
        assert!(run.entries().is_empty(), "{name}");
    }
}

/// A killed core leaves a partial folder before the rename, and a complete one
/// after it. Neither run reports a result.
#[test]
fn a_core_killed_around_the_rename_leaves_one_folder_and_no_result() {
    // A release build ignores the hook that holds the core at the rename.
    if common::release_core().is_some() || !cfg!(debug_assertions) {
        return;
    }
    for (label, prefix) in [("image-publish", ".agent-subprocess-"), ("image-published", "images-")] {
        let gate = TempDir::new("image-gate");
        let hook = format!("{label}:{}", gate.path.display());
        let image = png(8, 8);
        let mut run = Run::generating(json!(base64(&image)), &[(hooks::EXIT_GATE, &hook)]);
        let reached: PathBuf = gate.path.join("exited");
        assert!(eventually(PATIENCE, || reached.exists()), "{label}");
        run.core.child.kill().unwrap();
        let _ = run.core.child.wait();
        // Everything the core wrote before it died.
        loop {
            match run.core.next_line(PATIENCE) {
                Some(Line::Frame(frame)) => assert_ne!(frame["type"], "finished", "{label}"),
                Some(Line::Eof) => break,
                other => panic!("{label}: {other:?}"),
            }
        }
        let entries = run.entries();
        assert!(matches!(entries.as_slice(), [name] if name.starts_with(prefix)), "{label}: {entries:?}");
        let kept = run.destination().join(&entries[0]);
        assert_eq!(std::fs::read_dir(&kept).unwrap().count(), 1, "{label}");
        assert_eq!(std::fs::read(kept.join("image-1.png")).unwrap(), image, "{label}");
    }
}

/// A request shaped like an old SDK writes it never gets an image code or a
/// reset time. This does not run an old SDK.
#[test]
fn a_legacy_shaped_request_keeps_the_old_codes() {
    let run = Run::start(&image_server(json!("AAAA")), json!({"native_tools":["image_generation"]}), &[]);
    let result = run.result();
    assert_eq!(result["error"]["code"], "invalid_request", "{result}");
    assert!(result["error"].get("resets_at").is_none());

    let limited = json!({"version":"codex-cli 0.180.0",
        "account":image_server(json!("AAAA"))["account"],
        "run":{"steps":[
            {"emit":{"type":"thread.started", "thread_id":"test-thread"}},
            {"emit":{"type":"turn.failed", "error":{"message":"You've hit your usage limit."}}},
        ]}});
    let result = Run::start(&limited, json!({}), &[]).result();
    assert_eq!(result["error"]["code"], "quota_exceeded", "{result}");
    for member in ["tool", "resets_at"] {
        assert!(result["error"].get(member).is_none(), "{member}: {result}");
    }
}
