import { ArrowRight, TriangleAlert } from "lucide-react";
import { Button } from "@radix-ui/themes";
import { ToolButton, Status } from "./controls.jsx";
import { safeUrl, statusOf } from "./model.js";
import { DerivationLog } from "./log.jsx";
import { groupFailures } from "./failures.js";
import "./failures.css";

export function FailureSummary({ failures, inspect }) {
  if (!failures.length) return null;
  const [first] = failures;
  const blocked = new Set(
    failures.flatMap((f) =>
      f.downstream.filter((j) => statusOf(j) === "blocked").map((j) => j.id),
    ),
  );
  return (
    <div className="failure-summary">
      <TriangleAlert size={16} aria-hidden="true" />
      <span>
        <strong>{first.name}</strong> · {first.reason}
        {failures.length > 1 && (
          <>
            {" "}
            · {failures.length - 1} other failed{" "}
            {failures.length === 2 ? "job" : "jobs"}
          </>
        )}
        {blocked.size > 0 && <> · {blocked.size} blocked downstream</>}
      </span>
      <Button color="red" variant="soft" size="1" onClick={inspect}>
        Investigate <ArrowRight size={13} />
      </Button>
    </div>
  );
}

export function FailureDetails({
  failures,
  run,
  paused,
  inspectPackage,
  inspectJob,
  workflow,
}) {
  if (!failures.length) return null;
  const groups = groupFailures(failures);
  const repeated = new Set(groups.map((group) => group.path));
  function log(path, job) {
    return (
      path &&
      job &&
      run && (
        <DerivationLog
          collapsed
          runId={run.id}
          drvPath={path}
          jobId={job.key}
          live={false}
          paused={paused}
        />
      )
    );
  }
  return (
    <section aria-label="Failure investigation" className="failure-list">
      <header>
        <strong>Failed jobs · {failures.length}</strong>
        <ToolButton label="Inspect workflow steps" onClick={workflow} />
      </header>
      {groups.map(({ path, name, jobs }) => (
        <article key={path}>
          <header>
            <strong>
              Shared failure · {name} · {jobs.length} jobs
            </strong>
            <ToolButton
              label="Inspect package"
              onClick={() => inspectPackage(path)}
            />
          </header>
          <details>
            <summary>{path}</summary>
            {jobs.map(({ key, job, name }) => (
              <section key={key}>
                <ToolButton label={name} onClick={() => inspectJob(job)} />
                {log(path, job)}
              </section>
            ))}
          </details>
        </article>
      ))}
      {failures.map(
        ({ key, job, gh, steps, packages, downstream, name, reason }) => {
          const url = safeUrl(gh?.url || job?.url);
          return (
            <article key={key}>
              <header>
                <Status state="failed" compact />
                <strong>{name}</strong>
                {job?.system && <code>{job.system}</code>}
                <div>
                  {job?.invocationId && (
                    <ToolButton
                      label="Package activity"
                      onClick={() => inspectJob(job)}
                    />
                  )}
                  {url && <ToolButton label="Runner log ↗" href={url} />}
                </div>
              </header>
              {steps.map((step, i) => (
                <p key={i}>
                  Failed step ·{" "}
                  {url && Number.isInteger(step.number) ? (
                    <a
                      href={url.split("#")[0] + "#step:" + step.number + ":1"}
                      target="_blank"
                      rel="noreferrer"
                    >
                      {step.name} ↗
                    </a>
                  ) : (
                    step.name
                  )}
                </p>
              ))}
              {!steps.length && !packages.length && <p>{reason}</p>}
              {job && statusOf(job) === "success" && (
                <p>
                  The build command succeeded. GitHub reported a failure
                  elsewhere in this job.
                </p>
              )}
              {packages.some((item) => repeated.has(item.path)) && (
                <p>Shared derivation failure listed above.</p>
              )}
              {packages.some((item) => !repeated.has(item.path)) && (
                <div className="failure-evidence">
                  {packages
                    .filter((item) => !repeated.has(item.path))
                    .map(({ path, name, reason }, i) => (
                      <section key={i}>
                        <div className="failure-package">
                          <span>{reason}</span>
                          <code title={path}>{name}</code>
                          {path && (
                            <ToolButton
                              label="Inspect package"
                              onClick={() => inspectPackage(path)}
                            />
                          )}
                        </div>
                        {log(path, job)}
                      </section>
                    ))}
                  {packages.length === 50 && (
                    <p>
                      Showing up to 50 examples. See the runner log for all
                      failures.
                    </p>
                  )}
                </div>
              )}
              {downstream.length > 0 && (
                <details>
                  <summary>
                    {downstream.length} downstream{" "}
                    {downstream.length === 1 ? "job" : "jobs"} without a
                    successful result
                  </summary>
                  {downstream.map((child) => (
                    <div key={child.key}>
                      <Status state={child} />
                      <ToolButton
                        label={child.name}
                        onClick={() => inspectJob(child)}
                      />
                    </div>
                  ))}
                </details>
              )}
            </article>
          );
        },
      )}
    </section>
  );
}
