use super::*;
use crate::{Db, store};
use rusqlite::params;

fn fixture() -> Result<App> {
    let db = Db::open(":memory:")?;
    db.with(init)?;
    Ok(App::test(db))
}

fn append(app: &App, key: &str, events: Value) -> Result<()> {
    app.db.write(|tx|{
        let mut seq:i64=tx.query_row("SELECT coalesce(max(sequence),0) FROM events WHERE invocation_id=?",[key],|r|r.get(0))?;
        for mut event in array(&events).iter().cloned() {
            seq+=1;
            event["sequence"]=json!(seq);
            if event["occurredAtMs"].is_null() {event["occurredAtMs"]=json!(1000*seq);}
            tx.execute("INSERT INTO events(invocation_id,stream_id,sequence,received_at,event) VALUES (?,'report',?,?,?)",
                params![key,seq,event["occurredAtMs"].as_i64(),crate::canonical(&event)])?;
        }
        let run_key:String=tx.query_row("SELECT run_key FROM invocations WHERE id=?",[key],|r|r.get(0))?;
        store::bump(tx,&run_key)?;
        Ok(())
    })
}

fn publish(app: &App, id: u32, events: Value) -> Result<Value> {
    let run = json!({"repository":"test/packages","repositoryId":"21","workflow":"CI","runId":id.to_string(),
        "runAttempt":1,"startedAtMs":id*1000});
    let key=app.db.write(|tx|{
        let (key,_)=store::upsert_run(tx,&run,true)?;
        let reg=json!({"invocationId":key,"run":run,"job":{"jobId":"plan","kind":"planner","checkRunId":id.to_string()}});
        tx.execute("INSERT INTO invocations VALUES (?,?,?,1000)",params![key,key,crate::canonical(&reg)])?;
        Ok(key)
    })?;
    append(app, &key, events)?;
    app.db.with(|conn| Ok(store::run(conn, &key)?.unwrap()))
}

async fn ask(app: &App, run: &Value, args: Value) -> ApiResult<Value> {
    let params: Query = serde_json::from_value(args).unwrap();
    query(
        app,
        s(&run["id"]),
        &params,
        Some(&HashSet::from(["21".to_owned()])),
    )
    .await
}

#[test]
fn snapshots_are_scoped_and_heartbeat_is_not_a_terminal_outcome() -> Result<()> {
    let app = fixture()?;
    let run = publish(
        &app,
        1,
        json!([
            {"kind":"invocation_start"},
            {"kind":"activity_snapshot","drvPath":"p","status":"built","startedAtMs":3000,"finishedAtMs":4000,"labels":{"sourceStream":"results"}},
            {"kind":"activity_start","drvPath":"p","labels":{"sourceStream":"events"}},
            {"kind":"activity_stop","drvPath":"p","status":"finished","labels":{"sourceStream":"events"}},
            {"kind":"activity_start","drvPath":"p","labels":{"groupId":"another"}},
            {"kind":"snapshot","labels":{"sourceStream":"a","built":"1"}},
            {"kind":"snapshot","labels":{"sourceStream":"b","built":"3"}},
            {"kind":"snapshot","labels":{"sourceStream":"a","built":"2"}},
            {"kind":"heartbeat"},
            {"kind":"log_chunk"}
        ]),
    )?;
    app.db.with(|conn| {
        let report = project_run(conn, &run, 100_001, 90_000, false)?;
        let summary = project_runs(conn, std::slice::from_ref(&run), 100_001, 90_000)?;
        assert_eq!(report["run"], summary["runs"][0]);
        assert_eq!(report["run"]["status"], "stale");
        assert_eq!(report["jobs"][0]["terminal"], false);
        assert_eq!(report["jobs"][0]["metrics"]["built"], 5);
        assert_eq!(report["jobs"][0]["metrics"]["actualBuilds"], 1);
        assert_eq!(array(&report["activities"]).len(), 2);
        assert_eq!(report["activities"][0]["status"], "success");
        assert_eq!(report["activities"][1]["status"], "stale");
        assert_eq!(report["jobs"][0]["lastEventAt"].as_f64(), Some(9.));
        Ok(())
    })?;
    append(
        &app,
        s(&run["id"]),
        json!([
            {"kind":"invocation_finish","terminal":true,"status":"success"},
            {"kind":"invocation_finish","terminal":true,"status":"failed"}
        ]),
    )?;
    let report = app
        .db
        .with(|c| project_run(c, &run, 100_001, 90_000, false))?;
    assert_eq!(report["run"]["status"], "incomplete");
    assert_eq!(
        report["diagnostics"][0],
        "Conflicting invocation terminal events"
    );
    Ok(())
}

#[test]
fn recovered_report_yields_to_late_live_terminal_event() -> Result<()> {
    let app = fixture()?;
    let run = publish(&app, 1, json!([{"kind":"invocation_start"}]))?;
    let key = s(&run["id"]);
    app.db.write(|tx|{
        let events=json!([
            {"kind":"invocation_start","sequence":1,"occurredAtMs":1000},
            {"kind":"activity_snapshot","drvPath":"x","status":"built","sequence":2,"occurredAtMs":1500},
            {"kind":"invocation_finish","sequence":3,"occurredAtMs":2000,"terminal":true,"status":"success"}
        ]);
        let bytes=serde_json::to_vec(&events)?;
        let timeline=crate::digest(&bytes);
        tx.execute("INSERT INTO artifact_timelines VALUES (?,?)",params![timeline,zstd::bulk::compress(&bytes,3)?])?;
        let headers=json!([{"timeline":timeline,"registration":{"invocationId":"archive","job":{"jobId":"plan","kind":"planner","checkRunId":"1","startedAtMs":1000}},
            "events":[events[0],events[2]]}]);
        tx.execute("INSERT INTO artifact_reports VALUES (?,?,?)",params![key,"archive",headers.to_string()])?;
        Ok(())
    })?;
    let report = app
        .db
        .with(|c| project_run(c, &run, 30_000, 90_000, false))?;
    assert_eq!(report["run"]["status"], "success");
    assert_eq!(report["jobs"][0]["source"], "artifact");
    assert_eq!(report["activities"][0]["jobKey"], key);
    append(
        &app,
        key,
        json!([{"kind":"invocation_finish","terminal":true,"status":"failed"}]),
    )?;
    let report = app
        .db
        .with(|c| project_run(c, &run, 30_000, 90_000, false))?;
    assert_eq!(report["run"]["status"], "failed");
    assert_eq!(report["jobs"][0]["source"], "live");
    assert_eq!(report["activities"], json!([]));
    Ok(())
}

#[tokio::test]
async fn block_index_survives_restart_and_distinguishes_hits_from_actual_work() -> Result<()> {
    let app = fixture()?;
    let defs = json!([
        {"drvPath":"root","name":"tool","attributes":["alias"],"outputs":["out","dev"],"dependencies":["lib","absent"]},
        {"drvPath":"lib","name":"input","attributes":[],"dependencies":[]}
    ]);
    let bytes = serde_json::to_vec(&defs)?;
    let id = crate::digest(&bytes);
    app.db.with(|c| {
        c.execute(
            "INSERT INTO graph_blocks(id,data) VALUES (?,?)",
            params![id, zstd::bulk::compress(&bytes, 3)?],
        )?;
        Ok(())
    })?;
    let run = publish(
        &app,
        1,
        json!([
            {"kind":"plan","derivationBlock":{"id":id,"count":2},"labels":{"rootCache":"10,-"}},
            {"kind":"activity_snapshot","drvPath":"root","activityType":"download","status":"cached","startedAtMs":1000,"durationSeconds":2},
            {"kind":"activity_snapshot","drvPath":"root","activityType":"build","status":"built","startedAtMs":3000,"durationSeconds":12,"labels":{"buildSeconds":"7.5"}},
            {"kind":"invocation_finish","terminal":true,"status":"success"}
        ]),
    )?;
    let filter = json!({"packages":"","q":"ALIAS","status":"uncached"});
    assert_eq!(ask(&app, &run, filter.clone()).await?["pending"], true);
    wait_index(&app).await;
    let result = ask(&app, &run, filter.clone()).await?;
    assert_eq!(result["matched"], 1);
    let item = &result["items"][0];
    assert_eq!(item["status"], "built");
    assert_eq!(item["durationSeconds"].as_f64(), Some(7.5));
    assert_eq!(item["evidence"], json!(["download", "build"]));
    let detail = ask(&app, &run, json!({"package":"root"})).await?;
    assert_eq!(detail["package"]["missingOutputs"], json!(["dev"]));
    assert_eq!(detail["package"]["inputCount"], 1);
    app.db.with(|c| {
        c.execute("UPDATE graph_blocks SET data=NULL,remote='offline'", [])?;
        Ok(())
    })?;
    let app = App::test(app.db);
    assert_eq!(ask(&app, &run, filter).await?, result);
    let detail = ask(&app, &run, json!({"package":"root"})).await?;
    assert_eq!(detail["unavailable"], true);
    assert_eq!(detail["package"]["hasMetadata"], false);
    Ok(())
}

#[tokio::test]
async fn graph_both_directions_are_cycle_safe_and_only_follow_recorded_edges() -> Result<()> {
    let app = fixture()?;
    let run = publish(
        &app,
        1,
        json!([
            {"kind":"plan","derivations":[
                {"drvPath":"root","dependencies":["a","b","b","outside"]},
                {"drvPath":"a","dependencies":["middle"]},
                {"drvPath":"b","dependencies":["leaf"]},
                {"drvPath":"middle","dependencies":["leaf"]},
                {"drvPath":"leaf","name":"openssl","dependencies":["root"]},
                {"drvPath":"unrelated"}
            ]}
        ]),
    )?;
    let graph = ask(&app, &run, json!({"graph":"root"})).await?;
    assert_eq!(graph["reachable"], 4);
    assert_eq!(graph["missingEdges"], 1);
    assert_eq!(graph["items"][2]["indexed"], false);
    let graph = ask(&app, &run, json!({"graph":"root","q":"OPENSSL"})).await?;
    assert_eq!(graph["items"][0]["distance"], 2);
    let reverse = ask(
        &app,
        &run,
        json!({"graph":"leaf","direction":"consumers","target":"root"}),
    )
    .await?;
    assert_eq!(reverse["path"][1]["drvPath"], "b");
    assert_eq!(reverse["hops"], 2);
    assert_eq!(
        ask(&app, &run, json!({"graph":"root","target":"unrelated"})).await?["disconnected"],
        true
    );
    Ok(())
}

fn plan(name: &str, input: &str, selector: &str) -> Value {
    json!([
        {"kind":"plan_summary","total":3,"current":1,"entityId":"request"},
        {"kind":"plan","labels":{"rootCache":"0,1,0","dictionaryVersion":"2"},"derivations":[
            {"drvPath":name,"attributes":["private-tool"],"dependencies":[input,"fixed"],
             "inputOutputs":[{"outputs":["out"]},{"outputs":[selector]}],
             "identities":[{"set":"linux","attr":"private-tool","outputs":["out"]}]},
            {"drvPath":input,"attributes":["input"],"dependencies":[],"identities":[{"set":"linux","attr":"input","outputs":["out"]}]},
            {"drvPath":"fixed","attributes":["alias"],"identities":[{"set":"linux","attr":"alias","outputs":[selector]}]}
        ]},
        {"kind":"invocation_finish","terminal":true,"status":"success"}
    ])
}

#[tokio::test]
async fn impact_and_history_use_set_identity_and_never_expose_paths_in_checks() -> Result<()> {
    let app = fixture()?;
    let old = publish(&app, 1, plan("old", "input1", "out"))?;
    let run = publish(&app, 2, plan("new", "input2", "dev"))?;
    let impact = ask(&app, &run, json!({"impact":"","baseline":old["id"]})).await?;
    assert_eq!(impact["summary"]["changed"], 3);
    assert_eq!(impact["summary"]["downstream"], 1);
    assert_eq!(impact["summary"]["uncached"], 2);
    assert_eq!(impact["items"][0]["selectorChanges"], "−out +dev");
    let check = impact_check(&impact).unwrap();
    assert!(!check.to_string().contains("private-tool"));
    assert_eq!(
        check["title"],
        "3 changed (2 uncached) · 0 added · 0 removed · 0 unchanged roots"
    );
    let history = ask(&app, &run, json!({"package":"new"})).await?;
    assert_eq!(history["baseline"]["match"], "identity");
    assert_eq!(history["history"][0]["package"]["drvPath"], "old");
    let graph = ask(
        &app,
        &run,
        json!({"graph":"new","direction":"changes","baseline":old["id"]}),
    )
    .await?;
    assert_eq!(graph["compared"], 2);
    assert_eq!(graph["nodes"][1]["kind"], "outputs");
    assert_eq!(graph["nodes"][2]["kind"], "local");
    assert_eq!(
        ask(&app, &old, json!({"impact":"","baseline":run["id"]}))
            .await
            .unwrap_err()
            .status,
        404
    );
    let denied = query(&app, s(&run["id"]), &Query::new(), Some(&HashSet::new()))
        .await
        .unwrap_err();
    assert_eq!(denied.status, 404);
    for bad in [
        json!({"packages":"","limit":"101"}),
        json!({"graph":"new","offset":"-2"}),
        json!({"impact":"","status":"invalid"}),
    ] {
        assert_eq!(ask(&app, &run, bad).await.unwrap_err().status, 400);
    }
    Ok(())
}

#[tokio::test]
async fn completed_summaries_and_packages_refresh_after_late_evidence_in_one_millisecond()
-> Result<()> {
    let app = fixture()?;
    let run = publish(
        &app,
        1,
        json!([{"kind":"plan","derivations":[{"drvPath":"root","attributes":["alias"]}]}]),
    )?;
    let key = s(&run["id"]);
    app.db.write(|tx| {
        tx.execute(
            "INSERT INTO github VALUES (?,?,1000)",
            params![
                key,
                json!({"run":{"status":"completed","conclusion":"success"}}).to_string()
            ],
        )?;
        // Restore a pre-migration DB without the per-run revision.
        tx.execute(
            "DELETE FROM metadata WHERE key='view_revision:' || ?",
            [key],
        )?;
        Ok(())
    })?;
    let summaries = || {
        app.db.with(|conn| {
            let tx = conn.unchecked_transaction()?;
            app.views
                .project_runs(&tx, &store::list_runs(&tx)?, 50_000, 90_000)
        })
    };
    assert_eq!(summaries()?["runs"][0]["status"], "incomplete");
    assert_eq!(
        ask(&app, &run, json!({"package":"root"})).await?["package"]["status"],
        "unknown"
    );
    append(
        &app,
        key,
        json!([
            {"kind":"job","drvPath":"root","status":"cached","occurredAtMs":1000},
            {"kind":"invocation_finish","terminal":true,"status":"success","occurredAtMs":1000}
        ]),
    )?;
    assert_eq!(summaries()?["runs"][0]["status"], "success");
    assert_eq!(
        ask(&app, &run, json!({"package":"root"})).await?["package"]["status"],
        "cached"
    );
    Ok(())
}

#[test]
fn matrix_handoffs_are_joined_by_path_and_missing_workers_remain_explicit() -> Result<()> {
    let app = fixture()?;
    let run = publish(
        &app,
        1,
        json!([
            {"kind":"matrix_plan","matrixJobs":[
                {"id":"shared","kind":"shared","consumers":["kit"]},
                {"id":"kit","dependencies":["shared"],"stage":1},
                {"id":"blocked","dependencies":["kit"]},
                {"id":"missing","consumers":["extras"],"system":"aarch64-linux"}
            ]},
            {"kind":"queued","entityId":"kit"},
            {"kind":"blocked","entityId":"blocked"},
            {"kind":"invocation_finish","terminal":true,"status":"success"}
        ]),
    )?;
    let key = s(&run["id"]);
    for (inv, group, phase, label) in [
        ("publish", "shared", "publish", "publishedCount"),
        ("import", "kit", "import_prerequisites", "importedCount"),
    ] {
        let reg = json!({"invocationId":inv,"job":{"jobId":inv,"groupId":group}});
        app.db.write(|tx| {
            tx.execute(
                "INSERT INTO invocations VALUES (?,?,?,1200)",
                params![inv, key, reg.to_string()],
            )?;
            Ok(())
        })?;
        let labels = HashMap::from([(label, "2")]);
        append(
            &app,
            inv,
            json!([
                {"kind":"invocation_start"},
                {"kind":"phase_start","phase":phase},
                {"kind":"phase_finish","phase":phase,"status":"success","outputs":["shared-output",inv,"shared-output"],"labels":labels},
                {"kind":"invocation_finish","terminal":true,"status":"success"}
            ]),
        )?;
    }
    app.db.write(|tx|{
        let gh=json!({"run":{"status":"completed","conclusion":"failure"},"jobs":[
            {"name":"aarch64-linux / Packages / extras","checkRunId":"46","status":"queued","startedAt":500},
            {"name":"x86_64-linux / Packages / extras","checkRunId":"47","status":"queued","startedAt":500}]});
        tx.execute("INSERT INTO github VALUES (?,?,3000)",params![key,gh.to_string()])?;
        Ok(())
    })?;
    let report = app
        .db
        .with(|c| project_run(c, &run, 11_000, 90_000, false))?;
    let job = |id: &str| {
        array(&report["jobs"])
            .iter()
            .find(|j| j["id"] == id)
            .unwrap()
    };
    assert_eq!(
        job("kit")["handoffs"],
        json!([{"from":"publish","outputs":["shared-output"]}])
    );
    assert_eq!(job("kit")["metrics"]["imports"], 2);
    assert_eq!(job("kit")["stage"], 1);
    assert_eq!(job("blocked")["status"], "blocked");
    assert_eq!(job("missing")["status"], "incomplete");
    assert_eq!(job("missing")["checkRunId"], "46");
    assert!(report["run"]["firstRunnerStartedAt"].is_null());
    assert_eq!(report["run"]["workflowStatus"], "failed");
    Ok(())
}

#[tokio::test]
async fn history_never_picks_an_ambiguous_alias_and_explicit_baselines_can_be_older_than_the_page()
-> Result<()> {
    let app = fixture()?;
    let definition = |path: &str| json!({"drvPath":path,"name":path,"system":"x86_64-linux","attributes":["tool"],"dependencies":[]});
    let mut old = Value::Null;
    for id in 1..=11 {
        let path = format!("tool-{id}");
        let run = publish(
            &app,
            id,
            json!([{"kind":"plan","derivations":[definition(&path)]}]),
        )?;
        if id == 1 {
            old = run;
        }
    }
    publish(
        &app,
        12,
        json!([{"kind":"plan","derivations":[definition("left"),definition("right")]}]),
    )?;
    let head = publish(
        &app,
        13,
        json!([{"kind":"plan","derivations":[definition("new")]}]),
    )?;
    let result = ask(&app, &head, json!({"package":"new","baseline":old["id"]})).await?;
    assert_eq!(result["historyTruncated"], true);
    assert_eq!(array(&result["history"]).len(), 10);
    assert_eq!(result["history"][0]["match"], "ambiguous");
    assert!(result["history"][0]["package"].is_null());
    assert_eq!(result["history"][1]["match"], "attribute");
    assert_eq!(result["baseline"]["package"]["drvPath"], "tool-1");
    Ok(())
}

#[tokio::test]
async fn planner_masks_and_identities_survive_worker_plan_repeats() -> Result<()> {
    let app = fixture()?;
    let root = json!({"drvPath":"root","name":"pkg","attributes":["x","y"],"outputs":["out","dev"],
                    "identities":[{"set":"set","attr":"x","outputs":["out"]},{"set":"set","attr":"y","outputs":["dev"]}]});
    let run = publish(
        &app,
        1,
        json!([
            {"kind":"plan_summary","entityId":"id","total":1,"current":0},
            {"kind":"plan","derivations":[root],"labels":{"dictionaryVersion":"2","rootCache":"10"}},
            {"kind":"invocation_finish","terminal":true,"status":"success"}
        ]),
    )?;
    let key = s(&run["id"]);
    app.db.write(|tx| {
        let worker = json!({"invocationId":"worker","job":{"jobId":"worker","kind":"worker"}});
        tx.execute(
            "INSERT INTO invocations VALUES ('worker',?,?,2000)",
            params![key, worker.to_string()],
        )?;
        Ok(())
    })?;
    append(
        &app,
        "worker",
        json!([
            {"kind":"plan","derivations":[{"drvPath":"root","attributes":[]}]},
            {"kind":"job","drvPath":"root","status":"built","durationSeconds":22}
        ]),
    )?;
    let result = ask(&app, &run, json!({"package":"root"})).await?;
    let item = &result["package"];
    assert_eq!(item["attributes"], json!(["x", "y"]));
    assert_eq!(item["missingOutputs"], json!(["dev"]));
    assert_eq!(item["status"], "success");
    assert!(item["durationSeconds"].is_null());
    Ok(())
}

#[tokio::test]
async fn graph_pages_preserve_label_collation_and_collapse_duplicate_edges() -> Result<()> {
    let app = fixture()?;
    let mut rows = vec![json!({"drvPath":"root","dependencies":["1","2","3","4","5","6","1"]})];
    for (i, name) in ["Zlib", "Eclair", "éclair", "_foo", "libpq", "Libpq"]
        .iter()
        .enumerate()
    {
        rows.push(json!({"drvPath":(i+1).to_string(),"name":name}));
    }
    let run = publish(&app, 1, json!([{"kind":"plan","derivations":rows}]))?;
    let graph = ask(&app, &run, json!({"graph":"root"})).await?;
    let names: Vec<_> = array(&graph["items"])
        .iter()
        .map(|r| s(&r["name"]))
        .collect();
    assert_eq!(
        names,
        ["_foo", "Eclair", "éclair", "libpq", "Libpq", "Zlib"]
    );
    assert_eq!(graph["missingEdges"], 0);
    Ok(())
}
