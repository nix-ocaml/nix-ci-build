import { detailMetrics } from "./comparison.js";

// Baseline responses may contain large activity arrays. Only retain the
// measures, and fall back to run summaries if the full report is too large.
const limit = 32 * 1024 * 1024;
export async function fetchBaseline(id, signal) {
  const response = await fetch("/api/runs/" + encodeURIComponent(id), {
    cache: "no-store",
    headers: { Accept: "application/json" },
    signal,
  });
  if (!response.ok) {
    if ([401, 403, 404].includes(response.status)) return { unavailable: true };
    throw new Error("Baseline unavailable");
  }
  if (Number(response.headers.get("content-length")) > limit) {
    await response.body?.cancel();
    return { tooLarge: true };
  }
  const reader = response.body.getReader();
  const chunks = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > limit) {
      await reader.cancel();
      return { tooLarge: true };
    }
    chunks.push(value);
  }
  const data = await new Blob(chunks).text();
  signal.throwIfAborted();
  const payload = JSON.parse(data);
  if (payload.run?.id !== id) throw new Error("Baseline mismatch");
  return { metrics: detailMetrics(payload) };
}
