import React, { useEffect, useState } from "react";
import { Badge, Card, Flex, Grid, Heading, Text } from "@radix-ui/themes";

function Scan({ label, scan }) {
  const minutes = Math.max(
    0,
    Math.floor((Date.now() - scan.lastSuccess) / 60000),
  );
  const status = scan.lastFailure
    ? "Retrying"
    : scan.catchingUp
      ? "Catching up"
      : !scan.lastSuccess
        ? "Waiting"
        : scan.stale
          ? "Stale"
          : "Current";
  return (
    <Flex gap="2" align="center" wrap="wrap" justify="between">
      <Text size="2" weight="medium" style={{ overflowWrap: "anywhere" }}>
        {label}
      </Text>
      <Flex align="center" gap="2">
        {scan.lastSuccess && (
          <Text
            as="span"
            color="gray"
            size="1"
            title={new Date(scan.lastSuccess).toLocaleString()}
          >
            {minutes < 1
              ? "Just now"
              : minutes < 60
                ? minutes + "m ago"
                : Math.floor(minutes / 60) + "h ago"}
          </Text>
        )}
        <Badge
          color={
            status === "Current" ? "green" : scan.lastFailure ? "red" : "amber"
          }
        >
          {status}
        </Badge>
      </Flex>
    </Flex>
  );
}

export function SyncHealth() {
  const [health, setHealth] = useState(null);
  useEffect(() => {
    const controller = new AbortController();
    let timer;
    async function refresh() {
      try {
        const response = await fetch("/api/admin/health", {
          signal: controller.signal,
          cache: "no-store",
        });
        setHealth(response.ok ? await response.json() : false);
      } catch {
        if (!controller.signal.aborted) setHealth(false);
      } finally {
        if (!controller.signal.aborted) timer = setTimeout(refresh, 60_000);
      }
    }
    refresh();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, []);
  const { deliveries, installations, repositories } = health || {};
  const found = repositories?.reduce((sum, r) => sum + r.discovered, 0);
  const delayed = repositories?.filter((r) => r.lastFailure || r.stale).length;
  return (
    <Card asChild size="3" mt="4">
      <section aria-label="GitHub sync health">
        <Flex direction="column" gap="3">
          <Flex align="center" gap="2">
            <Heading size="3" as="h2">
              GitHub sync health
            </Heading>
            <Badge color="gray">Admin</Badge>
          </Flex>
          {!health ? (
            <Text size="2" color="gray">
              {health === false
                ? "Sync status unavailable. Retrying in a minute."
                : "Checking GitHub…"}
            </Text>
          ) : (
            <>
              <Scan scan={installations} label="Installation access" />
              <Scan
                scan={deliveries}
                label="Webhook deliveries · Last 72 hours"
              />
              <Grid columns={{ initial: "2", sm: "4" }} gap="2">
                {[
                  ["Failed", deliveries.failed],
                  ["Recovered", deliveries.recovered],
                  ["Outstanding", deliveries.outstanding],
                  ["Retries exhausted", deliveries.exhausted],
                ].map(([label, count]) => (
                  <Flex key={label} direction="column">
                    <Text size="1" color="gray">
                      {label}
                    </Text>
                    <Text
                      size="5"
                      weight="medium"
                      color={
                        count && label === "Retries exhausted"
                          ? "red"
                          : undefined
                      }
                    >
                      {count}
                    </Text>
                  </Flex>
                ))}
              </Grid>
              {deliveries.exhausted > 0 && (
                <Text size="2" color="red">
                  Check recent deliveries in the GitHub App settings for
                  failures that need manual redelivery.
                </Text>
              )}
              {!!repositories.length && (
                <details>
                  <summary style={{ cursor: "pointer" }}>
                    <Text size="2">
                      Run discovery · {found} {found === 1 ? "run" : "runs"}{" "}
                      found by polling · {delayed} delayed
                    </Text>
                  </summary>
                  <Flex mt="3" direction="column" gap="2">
                    {repositories.map((scan) => (
                      <Scan
                        key={scan.repository}
                        scan={scan}
                        label={
                          scan.repository + " · " + scan.discovered + " found"
                        }
                      />
                    ))}
                  </Flex>
                </details>
              )}
            </>
          )}
        </Flex>
      </section>
    </Card>
  );
}
