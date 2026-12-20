//! Linux-only read budget for machine-written documents. The timings and peak
//! resident sizes are meaningful only for a release build. Run with
//! `cargo test --release -p kage-cli --test document_read_budget -- --ignored --nocapture`.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use kage_plugin::typed_input::data_document::Class;
use serde::{Deserialize, Serialize};
use stav::Value;

const SIZES_KIB: [usize; 5] = [256, 512, 1024, 2048, 4096];
const FILE_ENV: &str = "KAGE_BUDGET_DOCUMENT";
const COUNT_ENV: &str = "KAGE_BUDGET_ENTRIES";
const CLASS: Class = Class {
    name: "cache",
    root: "Cache",
    schema: "struct Entry { name: Str, revision: Int, tags: List<Str>, enabled: Bool }\nstruct Cache { schema: Int, entries: Map<Str, Entry> }",
    version: 1,
    limit: 4 * 1024 * 1024,
    rebuildable: false,
};

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Cache {
    schema: i64,
    entries: BTreeMap<String, Entry>,
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
struct Entry {
    name: String,
    revision: i64,
    tags: Vec<String>,
    enabled: bool,
}

fn fixture(count: usize) -> Cache {
    let entries = (0..count)
        .map(|i| {
            let entry = Entry {
                name: format!("cached record {i:06}"),
                revision: 100_000 + i64::try_from(i).unwrap(),
                tags: vec!["local".into(), "indexed".into(), "ready".into()],
                enabled: true,
            };
            (format!("entry-{i:06}"), entry)
        })
        .collect();
    Cache { schema: 1, entries }
}

impl Cache {
    fn value(&self) -> Value {
        let entries = self
            .entries
            .iter()
            .map(|(key, entry)| {
                let record = Value::Struct {
                    name: "Entry".into(),
                    fields: vec![
                        ("name".into(), Value::Str(entry.name.clone())),
                        ("revision".into(), Value::Int(entry.revision)),
                        (
                            "tags".into(),
                            Value::List(entry.tags.iter().cloned().map(Value::Str).collect()),
                        ),
                        ("enabled".into(), Value::Bool(entry.enabled)),
                    ],
                };
                (key.clone(), record)
            })
            .collect();
        Value::Struct {
            name: "Cache".into(),
            fields: vec![
                ("schema".into(), Value::Int(self.schema)),
                ("entries".into(), Value::Map(entries)),
            ],
        }
    }
}

fn write_pair(dir: &Path, limit: usize) -> (PathBuf, PathBuf, usize) {
    let stav = dir.join(format!("{limit}.stav"));
    let json = stav.with_extension("json");
    let class = Class { limit, ..CLASS };
    let write = |data: &Cache| {
        class.write(&stav, &data.value()).unwrap();
        usize::try_from(fs::metadata(&stav).unwrap().len()).unwrap()
    };
    // Fixed-width records give each additional map entry the same rendered size.
    let two = write(&fixture(2));
    let stride = write(&fixture(3)) - two;
    let budget = limit.min(CLASS.limit);
    let count = 2 + (budget - two) / stride;
    let data = fixture(count);
    let size = write(&data);
    assert_eq!(size, two + (count - 2) * stride);
    assert!(size <= budget && budget - size < stride);
    let mut bytes = serde_json::to_vec(&data).unwrap();
    assert!(bytes.len() <= size);
    bytes.resize(size, b' ');
    fs::write(&json, bytes).unwrap();
    (stav, json, count)
}

fn status_kib(field: &str) -> u32 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|number| number.parse().ok())
        .unwrap()
}

fn measure<T>(read: impl FnOnce() -> T) -> T {
    let rss = status_kib("VmRSS:");
    fs::write("/proc/self/clear_refs", b"5").unwrap();
    let start = Instant::now();
    let value = read();
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let kib = status_kib("VmHWM:").saturating_sub(rss);
    println!("read-sample {ms} {kib}");
    value
}

#[test]
#[ignore = "child process of document_read_budget"]
fn measure_document_read() {
    let Some(path) = env::var_os(FILE_ENV).map(PathBuf::from) else {
        return;
    };
    let count = env::var(COUNT_ENV).unwrap().parse().unwrap();
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("stav") => {
            let value = measure(|| CLASS.read(&path).unwrap());
            let expected = fixture(count);
            assert_eq!(value.get("schema"), Some(&Value::Int(expected.schema)));
            let Some(Value::Map(entries)) = value.get("entries") else {
                panic!("missing cache entries");
            };
            assert_eq!(entries.len(), count);
            for (key, record) in entries {
                let entry = &expected.entries[key];
                assert!(matches!(record.get("name"), Some(Value::Str(s)) if s == &entry.name));
                assert_eq!(record.get("revision"), Some(&Value::Int(entry.revision)));
                assert_eq!(record.get("enabled"), Some(&Value::Bool(entry.enabled)));
                let tags = entry.tags.iter().cloned().map(Value::Str).collect();
                assert_eq!(record.get("tags"), Some(&Value::List(tags)));
            }
        }
        Some("json") => {
            let value =
                measure(|| serde_json::from_slice::<Cache>(&fs::read(&path).unwrap()).unwrap());
            assert_eq!(value, fixture(count));
        }
        _ => panic!("unknown fixture format"),
    }
}

fn medians(path: &Path, count: usize) -> (f64, u32) {
    let exe = env::current_exe().unwrap();
    let mut times = [0.0; 5];
    let mut peaks = [0; 5];
    for (time, peak) in times.iter_mut().zip(&mut peaks) {
        let child = Command::new(&exe)
            .args([
                "--exact",
                "measure_document_read",
                "--ignored",
                "--nocapture",
            ])
            .env(FILE_ENV, path)
            .env(COUNT_ENV, count.to_string())
            .output()
            .unwrap();
        let stdout = String::from_utf8(child.stdout).unwrap();
        assert!(
            child.status.success(),
            "{stdout}{}",
            String::from_utf8_lossy(&child.stderr)
        );
        let sample = stdout
            .lines()
            .find_map(|line| line.split_once("read-sample "))
            .unwrap()
            .1;
        let (ms, kib) = sample.split_once(' ').unwrap();
        *time = ms.parse().unwrap();
        *peak = kib.parse().unwrap();
    }
    times.sort_by(f64::total_cmp);
    peaks.sort_unstable();
    (times[2], peaks[2])
}

#[test]
#[ignore = "measures release-build read time and peak resident memory on Linux"]
fn document_read_budget() {
    let dir = tempfile::tempdir().unwrap();
    let mut derived = None;
    println!(
        "size KiB | entries | bytes | Stav ms | JSON ms | time ratio | Stav KiB | JSON KiB | memory ratio"
    );
    for size in SIZES_KIB {
        let (stav, json, count) = write_pair(dir.path(), size * 1024);
        let bytes = fs::metadata(&stav).unwrap().len();
        let (stav_ms, stav_kib) = medians(&stav, count);
        let (json_ms, json_kib) = medians(&json, count);
        let time = stav_ms / json_ms;
        let memory = f64::from(stav_kib) / f64::from(json_kib);
        println!(
            "{size} | {count} | {bytes} | {stav_ms:.3} | {json_ms:.3} | {time:.2} | {stav_kib} | {json_kib} | {memory:.2}"
        );
        if time <= 2.0 && memory <= 2.0 {
            derived = Some(size);
        }
    }
    println!(
        "derived limit: {}",
        derived.map_or_else(|| "none".into(), |s| format!("{s} KiB"))
    );
}
