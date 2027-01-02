use super::{
    Prepared, Timeline,
    normalize::{self, array, ms, s, string},
};
use crate::{
    digest,
    store::run_key,
    validate,
    views::{match_job, worker_name},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, Read, Seek},
    path::Path,
    sync::LazyLock,
};
use zip::ZipArchive;

// Hash planner members during normalization. Repeated manifests can take
// the cheaper hash-only path before deciding whether to import them again.
struct ManifestReader<'a> {
    input: &'a mut dyn Read,
    hash: Option<&'a mut Sha256>,
}
impl Read for ManifestReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.input.read(buf)?;
        if let Some(hash) = &mut self.hash {
            hash.update(&buf[..n]);
        }
        Ok(n)
    }
}

const MANIFEST: &str = "plan/execution-plan.json";

struct Files {
    zip: ZipArchive<File>,
    members: HashMap<String, (usize, u64)>,
    workers: Vec<String>,
}
impl Files {
    fn open(path: &Path, kind: &str) -> Result<Self> {
        static REPORT: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(
            r"^(?:plan/(?:planning|execution-plan|workflow-job|bootstrap)\.json|reports/(?:[a-zA-Z0-9_-]+/)?(?:execution\.json|workflow-job\.json|results\.json|events\.jsonl|execution-events\.jsonl))$").unwrap()
        });
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        ensure!(size <= 64 << 20, "Archive exceeds size limit");
        // zip indexes by name. Reject shadowed entries before choosing any
        // report based on that index, including a second execution plan.
        let count = super::zip_count::entry_count(&mut file)?;
        file.rewind()?;
        let mut zip = ZipArchive::new(file)?;
        ensure!(zip.len() == count, "Invalid ZIP directory");
        let prefix = match kind {
            "plan" => "plan/",
            "worker" => "reports/",
            _ => "",
        };
        let mut members = HashMap::new();
        let mut workers = Vec::new();
        let mut remaining = 96_u64 << 20;
        for i in 0..zip.len() {
            let entry = zip.by_index_raw(i)?;
            let name = format!("{prefix}{}", entry.name());
            if !REPORT.is_match(&name) {
                continue;
            }
            remaining = remaining
                .checked_sub(entry.size())
                .context("Report exceeds size limit")?;
            if let Some(dir) = name.strip_suffix("execution.json") {
                workers.push(dir.to_owned())
            }
            ensure!(
                members.insert(name, (i, entry.size())).is_none(),
                "Duplicate member"
            );
        }
        Ok(Self {
            zip,
            members,
            workers,
        })
    }
    fn consume<T>(&mut self, key: &str, f: impl FnOnce(&mut dyn Read) -> Result<T>) -> Result<T> {
        let &(index, len) = self.members.get(key).context("Missing structured report")?;
        let mut reader = self.zip.by_index(index)?.take(len + 1);
        let value = f(&mut reader)?;
        ensure!(
            io::copy(&mut reader, &mut io::sink())? == 0 && reader.limit() == 1,
            "Invalid member size"
        );
        Ok(value)
    }
    fn json(&mut self, key: &str) -> Result<Value> {
        if !self.members.contains_key(key) {
            return Ok(Value::Null);
        }
        let limit = if key.ends_with("/results.json") {
            128 << 20
        } else {
            16 << 20
        };
        ensure!(
            self.members[key].1 <= limit as u64,
            "Oversized report member"
        );
        self.consume(key, |r| {
            nix_ci_plan_import::bounded_json(BufReader::new(r), limit)
        })
    }
    fn digest(&mut self) -> Result<String> {
        self.consume(MANIFEST, |r| {
            let mut hasher = Sha256::new();
            io::copy(r, &mut hasher)?;
            Ok(hex::encode(hasher.finalize()))
        })
    }
    fn events(&mut self, path: &str, report: &Value, at: i64, out: &mut Timeline) -> Result<()> {
        for name in ["execution-events.jsonl", "events.jsonl"] {
            let key = format!("{path}{name}");
            if !self.members.contains_key(&key) {
                continue;
            }
            self.consume(&key, |input| {
                let mut reader = BufReader::new(input);
                let mut seq = 0;
                // A worker's plan can occupy one line before normalization
                // splits it into dictionary events. Bound both the raw row
                // and the decoded JSON independently of live gRPC batches.
                const MAX_LINE: usize = 32 << 20;
                let mut line = Vec::new();
                loop {
                    line.clear();
                    if reader
                        .by_ref()
                        .take(MAX_LINE as u64 + 1)
                        .read_until(b'\n', &mut line)?
                        == 0
                    {
                        break;
                    }
                    ensure!(line.len() <= MAX_LINE, "Event line too long");
                    if line == b"\n" {
                        continue;
                    }
                    let raw = nix_ci_plan_import::bounded_json(line.as_slice(), 128 << 20)?;
                    ensure!(
                        s(&raw["groupId"]).is_empty() || raw["groupId"] == report["groupId"],
                        "Inconsistent event group"
                    );
                    if matches!(s(&raw["type"]), "invocation_start" | "invocation_finish") {
                        continue;
                    }
                    seq += 1;
                    normalize::event(out, &raw, name, seq, at)?;
                    ensure!(out.cursor <= 150001, "Too many worker events");
                }
                Ok(())
            })?;
        }
        normalize::snapshot(out, &self.json(&format!("{path}results.json"))?, at)
    }
}

struct Identity<'a> {
    run: &'a Value,
    jobs: &'a [Value],
    plan_id: &'a str,
    bootstrap: &'a Value,
}
impl Identity<'_> {
    fn append(
        &self,
        p: &mut Prepared,
        report: &Value,
        info: &Value,
        group: &Value,
        plan_digest: Option<String>,
        content: impl FnOnce(&mut Timeline, i64) -> Result<()>,
    ) -> Result<()> {
        let started = ms(&report["startedAt"]).context("No start time")?;
        let finished = ms(&report["finishedAt"]).context("No end time")?;
        ensure!(started > 0 && started <= finished, "Invalid report time");
        let attempt = report
            .get("attemptId")
            .filter(|a| !a.is_null())
            .unwrap_or(&self.bootstrap["attemptId"]);
        if !info.is_null() {
            ensure!(
                same_run(self.run, &info["runId"])
                    && (self.run["repositoryId"].is_null()
                        || info["repositoryId"] == self.run["repositoryId"])
                    && s(&info["groupId"]) == s(&group["id"])
                    && string(&info["attemptId"]) == string(attempt),
                "Wrong job identity"
            );
        }
        let planner = group.is_null();
        let name = if planner {
            "Plan package sets".to_owned()
        } else {
            worker_name(group)
        };
        let check = string(&info["checkRunId"]);
        let job = match_job(self.jobs, &check, &name, s(&group["system"]));
        ensure!(check.is_empty() || job.is_some(), "Unrecognized job");
        let job = job.unwrap_or(&Value::Null);
        let id = digest(serde_json::to_vec(&json!([
            run_key(self.run),
            self.plan_id,
            job["checkRunId"],
            group["id"]
        ]))?);
        let registration = validate::registration(json!({
            "invocationId":format!("artifact:{id}"),"run":self.run,
            "job":{
                "jobId":if planner{"plan"}else{s(&group["id"])},
                "groupId":group["id"],"name":name,
                "kind":if planner{"planner"}else{s(&group["kind"])},
                "system":if s(&group["system"]).is_empty(){&self.bootstrap["system"]}else{&group["system"]},
                "jobAttempt":self.run["runAttempt"],"startedAtMs":started,
                "dependencies":group.get("needs").unwrap_or(&group["dependencies"]),
                "planId":self.plan_id,"githubJobUrl":job["url"],"checkRunId":job["checkRunId"],"matrix":info["matrix"]
            }
        }))?;
        let mut timeline = Timeline::new(p)?;
        timeline.push(json!({"kind":"invocation_start","occurredAtMs":started}))?;
        content(&mut timeline, finished)?;
        timeline.push(json!({"kind":"invocation_finish","occurredAtMs":finished,"terminal":true,"status":report["status"]}))?;
        timeline.finish(registration, plan_digest)
    }
}
fn same_run(run: &Value, id: &Value) -> bool {
    s(id).eq_ignore_ascii_case(&format!(
        "github:{}:{}",
        s(&run["repository"]),
        s(&run["runId"])
    ))
}
pub fn read(path: &Path, run: &Value, jobs: &[Value], options: &Value) -> Result<Prepared> {
    let kind = options["kind"].as_str().unwrap_or("report");
    let mut files = Files::open(path, kind)?;
    let planning = files.json("plan/planning.json")?;
    let bootstrap = files.json("plan/bootstrap.json")?;
    ensure!(
        bootstrap["runId"].is_null() || same_run(run, &bootstrap["runId"]),
        "Wrong run"
    );
    let same_attempt = bootstrap["attemptId"].is_null()
        || string(&bootstrap["attemptId"]) == string(&run["runAttempt"]);
    let mut prepared = Prepared::default();
    let mut chunks = Vec::new();
    let mut plan = Value::Null;
    let mut plan_digest = None;
    let existing = if kind == "worker" {
        let planner = options.get("planner").context("Missing planner")?;
        ensure!(
            run_key(&planner["registration"]["run"]) == run_key(run),
            "Wrong planner"
        );
        Some(planner)
    } else {
        ensure!(
            !planning.is_null() && files.members.contains_key(MANIFEST),
            "Missing plan"
        );
        let previous = options.get("previous").filter(|prev| {
            prev["planDigest"].is_string() && run_key(&prev["registration"]["run"]) == run_key(run)
        });
        if previous.is_some() {
            plan_digest = Some(files.digest()?)
        }
        if previous.is_some_and(|p| p["planDigest"].as_str() == plan_digest.as_deref()) {
            previous
        } else {
            let mut hash = (kind == "plan").then(Sha256::new);
            plan = files.consume(MANIFEST, |input| {
                let reader = ManifestReader {
                    input,
                    hash: hash.as_mut(),
                };
                nix_ci_plan_import::import(BufReader::new(reader), |row, block| {
                    if same_attempt {
                        if let Some((id, data)) = block {
                            prepared.blocks.insert(id, data);
                        }
                        chunks.push(row);
                    }
                    Ok(())
                })
            })?;
            plan_digest = hash.map(|hash| hex::encode(hash.finalize()));
            None
        }
    };
    let (plan_id, groups) = if let Some(header) = existing {
        (
            s(&header["registration"]["job"]["planId"]),
            array(&header["events"])
                .iter()
                .flat_map(|e| array(&e["matrixJobs"]))
                .collect::<Vec<_>>(),
        )
    } else {
        (
            s(&plan["planId"]),
            array(&plan["groups"]).iter().collect::<Vec<_>>(),
        )
    };
    ensure!(
        !plan_id.is_empty() && groups.len() <= 1024,
        "Invalid plan groups"
    );
    let mut by_id = HashMap::new();
    for group in groups {
        let id = group["id"].as_str().context("Invalid group")?;
        ensure!(by_id.insert(id, group).is_none(), "Duplicate group")
    }
    let identity = Identity {
        run,
        jobs,
        plan_id,
        bootstrap: &bootstrap,
    };
    if same_attempt && kind != "worker" {
        let info = files.json("plan/workflow-job.json")?;
        identity.append(
            &mut prepared,
            &planning,
            &info,
            &Value::Null,
            if kind == "plan" { plan_digest } else { None },
            |out, at| {
                if let Some(previous) = existing {
                    let events = array(&previous["events"]);
                    ensure!(events.len() >= 2, "Invalid prior plan");
                    for event in &events[1..events.len() - 1] {
                        let mut copy = event.clone();
                        copy["occurredAtMs"] = at.into();
                        out.push(copy)?;
                    }
                    Ok(())
                } else {
                    normalize::plan(out, &plan, at, chunks)
                }
            },
        )?;
    }
    if kind == "dictionary" {
        return Ok(prepared);
    }
    let mut seen = HashSet::new();
    for dir in std::mem::take(&mut files.workers) {
        let report = files.json(&format!("{dir}execution.json"))?;
        if string(&report["attemptId"]) != string(&run["runAttempt"]) {
            continue;
        }
        let id = s(&report["groupId"]);
        let group = by_id.get(id).context("Unknown group")?;
        ensure!(
            (options["groupId"].is_null() || options["groupId"] == id)
                && same_run(run, &report["runId"])
                && report["planId"] == plan_id
                && seen.insert(id.to_owned()),
            "Inconsistent worker report"
        );
        let info = files.json(&format!("{dir}workflow-job.json"))?;
        identity.append(&mut prepared, &report, &info, group, None, |out, at| {
            files.events(&dir, &report, at, out)
        })?;
    }
    Ok(prepared)
}
