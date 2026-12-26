import { createServer } from "node:http";
import { once } from "node:events";
import { gunzipSync } from "node:zlib";
import { mkdtemp } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test, TestApp } from "./fixtures";

test("shutdown flushes correlated OTLP records without private input", async () => {
  const batches = new Map<string, Buffer[]>();
  const collector = createServer(async (request, response) => {
    const chunks: Buffer[] = [];
    for await (const data of request) chunks.push(data);
    const path = request.url!;
    const batch = batches.get(path) ?? [];
    batch.push(gunzipSync(Buffer.concat(chunks)));
    batches.set(path, batch);
    response.writeHead(200, { "content-type": "application/x-protobuf" }).end();
  });
  collector.listen(0, "127.0.0.1");
  await once(collector, "listening");
  try {
    const address = collector.address();
    if (!address || typeof address === "string") throw new Error("missing TCP port");
    const app = new TestApp(await mkdtemp(join(tmpdir(), "keepsake-otel-")), false, {
      OTEL_EXPORTER_OTLP_ENDPOINT: `http://127.0.0.1:${address.port}/`,
    });
    const trace = "afeed00123456789abcdef0123456789";
    const parent = "1234567890abcdef";
    try {
      await app.start();
      await app.request.post("/api/profiles/1/facts?q=private-marker", {
        data: { prompt: "private-marker" },
        headers: { traceparent: `00-${trace}-${parent}-01`, tracestate: "test=private-marker" },
      });
      await app.request.get("/api/private-marker");
    } finally {
      await app.dispose();
    }
    const signal = (name: string) => Buffer.concat(batches.get(`/v1/${name}`) ?? []);
    for (const name of ["traces", "logs", "metrics"]) {
      const batch = signal(name);
      expect(batch.includes("/api/profiles/{profile_id}/facts")).toBe(true);
      expect(batch.includes("private-marker")).toBe(false);
    }
    expect(signal("traces").includes(Buffer.from(parent, "hex"))).toBe(true);
    expect(signal("traces").includes(Buffer.from(trace, "hex"))).toBe(true);
    expect(signal("logs").includes(Buffer.from(trace, "hex"))).toBe(true);
    expect(signal("logs").includes("request complete")).toBe(true);
    expect(signal("metrics").includes("http.server.request.duration")).toBe(true);
  } finally {
    collector.close();
  }
});

test.describe("unreachable OTLP collector", () => {
  test.use({ serverSettings: { OTEL_EXPORTER_OTLP_ENDPOINT: "http://127.0.0.1:1" } });
  test("the application stays available", async ({ app }) => {
    expect((await app.request.get("/api/health")).ok()).toBe(true);
  });
});
