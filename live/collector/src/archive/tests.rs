//! Real ZIPs, SQLite and the deployed zstd codec. The golden IDs and hashes
//! below were captured from the original Node archive and evidence importers.
use super::*;
use crate::{App, views};
use tempfile::NamedTempFile;
use zip::{ZipWriter, write::SimpleFileOptions};

const PLAN: &str = "plan-261ad39a384e62b27f717e563e0cd1f4";
const LARGE: &str = "plan-46c94c1e9d6917f2ab8d2f4322b034ba";
const KEY: &str = "github:org/repo:9:1";
type Files = BTreeMap<String, Value>;

fn run() -> Value {
    json!({"repository":"org/repo","repositoryId":"42","runId":"9","runAttempt":1})
}

fn jobs() -> Vec<Value> {
    [
        "Plan package sets",
        "Prerequisites / x, y",
        "Packages / x",
        "Packages / y",
    ]
    .iter()
    .enumerate()
    .map(|(n, label)| {
        json!({
            "name":format!("packages / linux / {label}"),
            "id":(n+1).to_string(),"checkRunId":(n+10).to_string(),
            "url":format!("https://github.com/org/repo/actions/runs/9/job/{}",n+1),
            "status":"completed","conclusion":if n==3 {"failure"} else {"success"}
        })
    })
    .collect()
}

fn manifest() -> Value {
    json!({"version":1,"plan":{
        "groups":[
            {"id":"base","kind":"shared","system":"linux","consumers":["x","y"],"needs":[]},
            {"id":"x","kind":"package","system":"linux","consumers":["x"],"needs":["base"]},
            {"id":"y","kind":"package","system":"linux","consumers":["y"],"needs":["base"]}
        ],
        "requests":[{"roots":[{"drvPath":"a.drv","outputs":["out"]}]}]
    },"graph":{"a.drv":{"outputs":{"out":"a"}}},"cachedPaths":["a"]})
}

fn large_manifest() -> Value {
    let mut value = manifest();
    for n in 0..300 {
        let attrs = if n > 150 {
            vec!["αβ".repeat(450), "xyz".repeat(300)]
        } else {
            vec![]
        };
        value["graph"][format!("/nix/store/{n}.drv")] = json!({
            "name":format!("café–{n}"),"system":"linux","outputs":{"3":"b","12":"a","out":"default"},
            "inputDrvs":{"a.drv":["out"],"lib.drv":["lib","dev"]},
            "attrs":attrs,"env":{"password":"unrelated fixture data"}
        });
    }
    let roots = &value["plan"]["requests"][0]["roots"];
    value["plan"]["requests"] = json!([{"id":"x","roots":roots},{"id":"y","roots":roots}]);
    value["attributes"] = json!([{"set":"x","attr":"","drvPath":"a.drv"},{"set":"y","attr":"alias","drvPath":"a.drv"}]);
    value["runners"] = json!({"linux":"ubuntu-latest"});
    value
}

fn files(plan: Value, plan_id: &str) -> Files {
    let identity = json!({"runId":"github:org/repo:9","attemptId":"1","repositoryId":"42"});
    let mut planner = identity.clone();
    planner["checkRunId"] = json!("10");
    let report = json!({"startedAt":1,"finishedAt":2,"status":"success"});
    let mut files = Files::from([
        ("plan/execution-plan.json".into(), plan),
        ("plan/bootstrap.json".into(), identity.clone()),
        ("plan/planning.json".into(), report.clone()),
        ("plan/workflow-job.json".into(), planner),
        (
            "aggregate/index.html".into(),
            json!("<script>ignored()</script>"),
        ),
        (
            "reports/base/logs/private.log".into(),
            json!("should never appear"),
        ),
    ]);
    for (name, check, phase) in [
        ("base", "11", "publish"),
        ("x", "12", "import_prerequisites"),
    ] {
        let mut info = identity.clone();
        info["groupId"] = name.into();
        let mut worker = info.clone();
        info["checkRunId"] = check.into();
        worker["planId"] = plan_id.into();
        worker
            .as_object_mut()
            .unwrap()
            .extend(report.as_object().unwrap().clone());
        let path = format!("reports/{name}/");
        files.insert(format!("{path}workflow-job.json"), info);
        files.insert(format!("{path}execution.json"), worker);
        let mut event =
            json!({"time":2,"type":"phase_finish","phase":phase,"status":"success","groupId":name});
        if name == "base" {
            event["published"] = json!(["bin"]);
        } else {
            event["imported"] = json!(["bin", "bash"]);
        }
        files.insert(format!("{path}execution-events.jsonl"), event);
    }
    files
}

// Prefix stripping simulates the three different upload roots.
fn archive(files: &Files, prefix: &str) -> Result<NamedTempFile> {
    let mut file = NamedTempFile::new()?;
    let mut zip = ZipWriter::new(file.as_file_mut());
    for (path, value) in files {
        let Some(name) = path.strip_prefix(prefix) else {
            continue;
        };
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated),
        )?;
        if let Some(text) = value.as_str() {
            zip.write_all(text.as_bytes())?;
        } else {
            serde_json::to_writer(&mut zip, value)?;
        }
    }
    zip.finish()?;
    Ok(file)
}

fn read(files: &Files, prefix: &str, options: Value) -> Result<Prepared> {
    let zip = archive(files, prefix)?;
    import::read(zip.path(), &run(), &jobs(), &options)
}

fn db() -> Result<Db> {
    let db = Db::open(":memory:")?;
    db.write(|tx| {
        let (key, _) = store::upsert_run(tx, &run(), true)?;
        assert_eq!(key, KEY);
        Ok(())
    })?;
    Ok(db)
}

fn persist(db: &Db, id: &str, p: &Prepared) -> Result<()> {
    assert!(db.write(|tx| save(tx, KEY, id, p))?);
    Ok(())
}

fn report(db: &Db, id: &str, index: usize) -> Result<Value> {
    db.with(|conn| {
        let mut header = store::artifact_headers(conn, KEY, Some(id))?.remove(index);
        header["events"] = Value::Array(store::artifact_events(conn, &header)?);
        Ok(header)
    })
}

fn count(db: &Db, table: &str) -> Result<i64> {
    db.with(|conn| {
        Ok(
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })?,
        )
    })
}

#[test]
fn worker_plan_can_exceed_the_live_batch_size() -> Result<()> {
    let mut files = files(manifest(), PLAN);
    let planner = read(&files, "plan/", json!({"kind":"plan"}))?;
    let downloads = vec![format!("/nix/store/{}-lib", "a".repeat(32)); 90_000];
    let row = json!({"time":2,"groupId":"base","type":"plan","plan":{"downloads":downloads}});
    assert!(row.to_string().len() > 4 << 20);
    files.insert("reports/base/events.jsonl".into(), row);
    let worker = read(
        &files,
        "reports/base/",
        json!({"kind":"worker","planner":planner.headers[0],"groupId":"base"}),
    )?;
    let db = db()?;
    persist(&db, "worker", &worker)?;
    let events = &report(&db, "worker", 0)?["events"];
    assert_eq!(events[2]["labels"]["downloads"], "90000");
    Ok(())
}

#[tokio::test]
async fn plan_worker_and_combined_imports_share_evidence() -> Result<()> {
    let db = db()?;
    let files = files(manifest(), PLAN);
    let zip = archive(&files, "plan/")?;
    let planner = prepare(zip.path().to_owned(), run(), jobs(), json!({"kind":"plan"})).await?;
    assert!(planner.blocks.is_empty());
    let header = &planner.headers[0];
    assert_eq!(
        header["registration"]["invocationId"],
        "artifact:d5489947950bd45f51c4691f1f125bb734e6624a83be1c78a0b7bb58e38928e3"
    );
    assert_eq!(header["registration"]["job"]["planId"], PLAN);
    assert_eq!(
        header["planDigest"],
        digest(serde_json::to_vec(&manifest())?)
    );
    assert_eq!(
        header["timeline"],
        "0f69b6fccdd7c3e902e23fad7641e9b1f909872d8199e9bab5f0f0da373a8816"
    );
    let summary = header["events"].as_array().unwrap();
    assert_eq!(summary.len(), 4);
    assert_eq!(summary[1]["kind"], "plan_summary");
    assert_eq!(summary[1]["current"], 1);
    assert_eq!(summary[1]["total"], 1);
    assert_eq!(summary[2]["matrixJobs"][0]["stage"], 0);
    assert_eq!(summary[2]["matrixJobs"][2]["stage"], 1);
    persist(&db, "plan", &planner)?;
    let previous = report(&db, "plan", 0)?;
    assert_eq!(previous["events"][3]["labels"]["rootCache"], "1");
    let worker = read(
        &files,
        "reports/base/",
        json!({"kind":"worker","planner":header,"groupId":"base"}),
    )?;
    persist(&db, "worker", &worker)?;
    assert_eq!(
        report(&db, "worker", 0)?["events"][1]["labels"]["publishedCount"],
        "1"
    );
    let combined = read(&files, "", json!({"previous":previous}))?;
    assert_eq!(combined.headers.as_array().unwrap().len(), 3);
    assert_eq!(combined.headers[1], worker.headers[0]);
    persist(&db, "report", &combined)?;
    let epoch = db.with(store::revision)?;
    assert!(!db.write(|tx| save(tx, KEY, "report", &combined))?);
    assert_eq!(db.with(store::revision)?, epoch);
    assert_eq!(count(&db, "artifact_timelines")?, 3);
    let consumer = report(&db, "report", 2)?;
    assert_eq!(
        consumer["registration"]["job"]["dependencies"],
        json!(["base"])
    );
    assert_eq!(consumer["events"][1]["labels"]["importedCount"], "2");
    assert_eq!(consumer["events"][1]["outputs"], json!(["bin", "bash"]));
    assert_eq!(consumer["events"][2]["terminal"], true);
    assert!(!consumer.to_string().contains("should never appear"));
    Ok(())
}

#[test]
fn large_unicode_plan_matches_node_chunks_and_reuses_only_verified_planners() -> Result<()> {
    let db = db()?;
    let mut files = files(large_manifest(), LARGE);
    let planner = read(&files, "plan/", json!({"kind":"plan"}))?;
    assert_eq!(planner.headers[0]["registration"]["job"]["planId"], LARGE);
    assert_eq!(
        planner.headers[0]["timeline"],
        "05ddc35c43107d2e6202cfc66739bdcae9c33ed5edb26f555afa3f5e7283188f"
    );
    assert_eq!(planner.blocks.len(), 3);
    for (n, hash) in [
        (
            128,
            "de3b6ce89ce1d5aef9f5bfabc71ee5fc8521c59b1f3fa6aa0dd1657d3de29e77",
        ),
        (
            110,
            "873d27c4d94d7e7ed06bc9c88a6e2f73ad71214dbfa4e3b20341bdb023af0be7",
        ),
        (
            63,
            "57e25a2c4bc67604e5eb53a4f54ee88e6d9542cd50cc4965709c4c6ff7da57e8",
        ),
    ] {
        let data = zstd::decode_all(planner.blocks[hash].as_slice())?;
        assert_eq!(digest(&data), hash);
        let nodes: Vec<Value> = serde_json::from_slice(&data)?;
        assert_eq!(nodes.len(), n);
        assert!(!String::from_utf8(data)?.contains("unrelated fixture data"));
        if n == 128 {
            assert_eq!(nodes[0]["identities"][1]["attr"], "alias");
            assert_eq!(nodes[1]["outputNames"], json!(["3", "12", "out"]));
        }
    }
    persist(&db, "plan", &planner)?;
    let previous = report(&db, "plan", 0)?;
    let reused = read(&files, "", json!({"previous":previous}))?;
    let full = read(&files, "", json!({}))?;
    assert_eq!(reused.headers, full.headers);
    assert_eq!(reused.timelines, full.timelines);
    assert!(reused.blocks.is_empty());
    assert!(!full.blocks.is_empty());
    persist(&db, "report", &reused)?;
    assert_eq!(count(&db, "graph_blocks")?, 3);
    let mut unrelated = previous.clone();
    unrelated["registration"]["run"]["runAttempt"] = json!(2);
    assert!(
        !read(&files, "", json!({"previous":unrelated}))?
            .blocks
            .is_empty()
    );
    files.get_mut("plan/workflow-job.json").unwrap()["checkRunId"] = json!("999");
    assert!(read(&files, "", json!({"previous":previous})).is_err());
    files.get_mut("plan/workflow-job.json").unwrap()["checkRunId"] = json!("10");
    files.get_mut("plan/execution-plan.json").unwrap()["cachedPaths"] = json!([]);
    let changed = read(&files, "", json!({"previous":previous,"kind":"dictionary"}))?;
    assert_ne!(changed.headers[0]["registration"]["job"]["planId"], LARGE);
    assert_eq!(changed.headers.as_array().unwrap().len(), 1);
    assert!(!changed.blocks.is_empty());
    Ok(())
}

#[test]
fn fully_cached_plan_has_no_workers_and_reruns_exclude_old_attempts() -> Result<()> {
    let mut cached = manifest();
    cached["plan"]["groups"] = json!([]);
    let mut members = files(cached, "");
    members.retain(|name, _| name.starts_with("plan/"));
    let plan = read(&members, "", json!({}))?;
    let db = db()?;
    persist(&db, "cached", &plan)?;
    let detail =
        db.with(|c| views::project_run(c, &store::run(c, KEY)?.unwrap(), 3000, 90_000, false))?;
    assert_eq!(detail["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(detail["run"]["planSummary"], json!({"cached":1,"total":1}));
    let old = archive(&files(manifest(), PLAN), "")?;
    let mut rerun = run();
    rerun["runAttempt"] = json!(2);
    let ignored = import::read(old.path(), &rerun, &jobs(), &json!({}))?;
    assert_eq!(ignored.headers, json!([]));
    assert!(ignored.timelines.is_empty() && ignored.blocks.is_empty());
    Ok(())
}

#[test]
fn worker_lines_and_snapshot_are_normalized_without_copying_arbitrary_fields() -> Result<()> {
    let db = db()?;
    let mut files = files(manifest(), PLAN);
    let input = [
        json!({"type":"invocation_start"}),
        json!({"type":"activity-start","time":1.25,"state":"building","drvPath":"a.drv","sequence":99,
            "derivationBlock":{"id":"untrusted"},"message":"private log"}),
        json!({"type":"request-wait","requestId":"r1"}),
        json!({"type":"request-wait-ended","requestId":"r1"}),
        json!({"type":"cache-import-start"}),
        json!({"type":"root-failure","failure":{"drvPath":"b.drv","name":"blocked","message":"private log"}}),
        json!({"type":"log_chunk","logChunk":"private log"}),
        json!({"type":"invocation_finish","status":"failed"}),
    ];
    files.insert(
        "reports/x/events.jsonl".into(),
        Value::String(
            input
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    );
    files.insert("reports/x/results.json".into(),json!({
        "context":{"groupId":"x","attemptId":"1","elapsedSeconds":1.0},
        "jobs":[{"drvPath":"a.drv","state":"built","attrs":["hello"]},{"drvPath":"b.drv","state":"cached"}],
        "derivations":[{"drvPath":"a.drv","buildSeconds":1,"state":"built"},{"drvPath":"b.drv","downloadSeconds":1,"state":"cached"}],
        "cacheReuse":[{"state":"imported"}],"uploads":[{"state":"uploaded"}],
        "log":"private log"
    }));
    let prepared = read(&files, "", json!({}))?;
    persist(&db, "worker", &prepared)?;
    let job = report(&db, "worker", 2)?;
    let events = job["events"].as_array().unwrap();
    assert!(!job.to_string().contains("private log"));
    assert!(!job.to_string().contains("untrusted"));
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event["sequence"], i + 1);
    }
    assert_eq!(events[2]["occurredAtMs"], 1250);
    assert_eq!(events[2]["activityType"], "build");
    assert_eq!(events[2]["labels"]["sourceSequence"], "99");
    assert_eq!(events[3]["activityType"], "wait");
    assert_eq!(events[4]["kind"], "activity_stop");
    assert_eq!(events[5]["kind"], "cache_reuse");
    assert_eq!(events[6]["kind"], "failure");
    assert_eq!(events[6]["drvPath"], "b.drv");
    assert_eq!(events[9]["activityType"], "build");
    assert_eq!(events[10]["activityType"], "download");
    let result = &events[11];
    assert_eq!(result["kind"], "snapshot");
    for metric in [
        "built",
        "cached",
        "actualBuilds",
        "actualDownloads",
        "imports",
        "uploads",
    ] {
        assert_eq!(result["labels"][metric], "1");
    }
    assert_eq!(events[12]["kind"], "invocation_finish");
    assert_eq!(events[12]["status"], "success");
    Ok(())
}

#[test]
fn bad_manifest_or_unrelated_identity_cannot_commit_partial_evidence() -> Result<()> {
    let mut original = files(manifest(), PLAN);
    let planner = read(&original, "plan/", json!({"kind":"plan"}))?;
    for (member, key, value) in [
        ("plan/bootstrap.json", "runId", "unrelated"),
        ("plan/workflow-job.json", "repositoryId", "unrelated"),
        ("reports/x/workflow-job.json", "groupId", "base"),
        ("reports/x/workflow-job.json", "checkRunId", "999"),
        ("reports/x/execution.json", "planId", "unrelated"),
        ("reports/x/execution-events.jsonl", "groupId", "base"),
    ] {
        let mut wrong = original.clone();
        wrong.get_mut(member).unwrap()[key] = json!(value);
        assert!(read(&wrong, "", json!({})).is_err(), "{member} {key}");
    }
    let header = &planner.headers[0];
    assert!(
        read(
            &original,
            "reports/base/",
            json!({"kind":"worker","planner":header,"groupId":"x"})
        )
        .is_err()
    );
    let mut old = header.clone();
    old["registration"]["run"]["runAttempt"] = json!(2);
    assert!(
        read(
            &original,
            "reports/base/",
            json!({"kind":"worker","planner":old,"groupId":"base"})
        )
        .is_err()
    );
    for bad in [
        "{}",
        r#"{"version":1,"graph":{},"graph":{},"plan":{"groups":[]}}"#,
        r#"{"graph":"#,
    ] {
        let mut archive = original.clone();
        archive.insert("plan/execution-plan.json".into(), json!(bad));
        assert!(read(&archive, "", json!({})).is_err());
    }
    original.insert("reports/x/events.jsonl".into(), json!("not json"));
    assert!(read(&original, "", json!({})).is_err());
    let mut broken = large_manifest();
    broken["graph"]["bad.drv"] = json!({"system":"x".repeat(129)});
    let db = db()?;
    let result = read(&files(broken, LARGE), "plan/", json!({"kind":"plan"}))
        .and_then(|prepared| persist(&db, "bad", &prepared));
    assert!(result.is_err());
    for table in ["artifact_reports", "graph_blocks", "artifact_timelines"] {
        assert_eq!(count(&db, table)?, 0);
    }
    Ok(())
}

#[test]
fn duplicate_zip_members_and_groups_are_rejected() -> Result<()> {
    let mut files = files(manifest(), PLAN);
    let duplicate = files["reports/base/execution.json"].clone();
    files.insert("reports/extra/execution.json".into(), duplicate);
    assert!(read(&files, "", json!({})).is_err());
    let mut cyclic = manifest();
    cyclic["plan"]["groups"][0]["needs"] = json!(["x"]);
    files.insert("plan/execution-plan.json".into(), cyclic);
    assert!(read(&files, "plan/", json!({"kind":"plan"})).is_err());
    files.insert("plan/execution-plan.json".into(), manifest());
    // ZipWriter disallows duplicate names, so use a second same-length name
    // then rewrite both its local and central directory entries.
    files.insert(
        "plan/plannina.json".into(),
        files["plan/planning.json"].clone(),
    );
    let zip = archive(&files, "plan/")?;
    let mut bytes = std::fs::read(zip.path())?;
    let pattern = b"plannina.json";
    let mut n = 0;
    for i in 0..bytes.len() - pattern.len() {
        if bytes[i..].starts_with(pattern) {
            bytes[i + 7] = b'g';
            n += 1;
        }
    }
    assert_eq!(n, 2);
    std::fs::write(zip.path(), &bytes)?;
    assert!(import::read(zip.path(), &run(), &jobs(), &json!({"kind":"plan"})).is_err());
    Ok(())
}

#[tokio::test]
async fn restart_after_legacy_compaction_preserves_revision_cursor_and_shared_blocks() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("old.sqlite");
    let nodes: Vec<Value> = (0..128).map(|n| json!({
        "drvPath":format!("/nix/store/{n}.drv"),"dependencies":["lib.drv"],"outputs":[format!("out-{n}")]
    })).collect();
    let records = [
        json!({"sequence":1,"kind":"invocation_start","occurredAtMs":1000}),
        json!({"sequence":2,"kind":"plan_summary","occurredAtMs":2000,"current":128,"total":128}),
        json!({"sequence":3,"kind":"plan","occurredAtMs":2000,"derivations":nodes}),
        json!({"sequence":4,"kind":"invocation_finish","occurredAtMs":3000,"status":"success","terminal":true}),
    ];
    let mut registration = json!({"invocationId":"live","run":run(),"job":{"jobId":"plan","kind":"planner","checkRunId":"10"}});
    let epoch = {
        let db = Db::open(&path)?;
        let epoch = db.write(|tx| {
            store::upsert_run(tx, &run(), true)?;
            tx.execute(
                "INSERT INTO invocations VALUES ('live',?,?,1000)",
                params![KEY, canonical(&registration)],
            )?;
            tx.execute("INSERT INTO streams VALUES ('live','report',4)", [])?;
            for event in &records {
                tx.execute(
                    "INSERT INTO events(invocation_id,stream_id,sequence,received_at,event)
                    VALUES ('live','report',?,2000,?)",
                    params![event["sequence"].as_i64(), canonical(event)],
                )?;
            }
            registration["invocationId"] = "archive".into();
            let legacy = json!([{"registration":registration,"events":records}]).to_string();
            for id in ["plan", "combined"] {
                tx.execute(
                    "INSERT INTO artifact_reports VALUES (?,?,?)",
                    params![KEY, id, legacy],
                )?;
            }
            store::bump(tx, KEY)
        })?;
        compact(&db)?;
        // Simulate a crash after rows committed and before the final marker.
        db.with(|c| {
            c.execute("DELETE FROM metadata WHERE key='compact_evidence'", [])?;
            Ok(())
        })?;
        epoch
    };
    let db = Db::open(&path)?;
    compact(&db)?;
    compact(&db)?;
    assert_eq!(count(&db, "artifact_timelines")?, 1);
    assert_eq!(count(&db, "graph_blocks")?, 1);
    assert_eq!(db.with(store::revision)?, epoch);
    let cursor: i64 =
        db.with(|c| Ok(c.query_row("SELECT last_sequence FROM streams", [], |r| r.get(0))?))?;
    assert_eq!(cursor, 4);
    let events = db.with(|c| store::events(c, KEY, false))?;
    let block = &events[2]["derivationBlock"];
    assert_eq!(block["count"], 128);
    assert!(events[2]["derivations"].is_null());
    assert_eq!(
        report(&db, "combined", 0)?["events"][2]["derivationBlock"],
        *block
    );
    let app = App::test(db);
    let raw = app.read_block(block["id"].as_str().unwrap()).await?;
    assert_eq!(serde_json::from_slice::<Vec<Value>>(&raw)?, nodes);
    Ok(())
}

#[test]
fn combined_report_recovers_handoffs_but_keeps_a_github_setup_failure() -> Result<()> {
    let db = db()?;
    let combined = read(&files(manifest(), PLAN), "", json!({}))?;
    db.write(|tx| {
        crate::sync::update_snapshot(tx, KEY, &json!({
            "source":"api","metadata":run(),"jobs":jobs(),
            "run":{"status":"completed","conclusion":"failure","startedAt":1000,"updatedAt":51000}
        }))?;
        save(tx, KEY, "combined", &combined)?;
        Ok(())
    })?;
    db.with(|c| {
        let metadata = store::run(c, KEY)?.unwrap();
        let detail = views::project_run(c, &metadata, 60000, 90000, false)?;
        assert_eq!(detail["run"]["workflowStatus"], "failed");
        assert_eq!(detail["run"]["telemetryStatus"], "incomplete");
        let job = |id: &str| {
            detail["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|j| j["id"] == id)
                .unwrap()
        };
        assert_eq!(job("y")["githubStatus"], "failed");
        assert_eq!(job("y")["status"], "incomplete");
        assert_eq!(job("x")["metrics"]["imports"], 2);
        assert_eq!(
            job("x")["handoffs"],
            json!([{"from":job("base")["key"],"outputs":["bin"]}])
        );
        // The run list needs only materialized summaries, never the cold timelines.
        c.execute("DELETE FROM artifact_timelines", [])?;
        let summary = views::project_run(c, &metadata, 60000, 90000, true)?;
        assert_eq!(summary["run"], detail["run"]);
        Ok(())
    })
}
