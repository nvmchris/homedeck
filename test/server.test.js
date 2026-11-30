const test = require("node:test");
const assert = require("node:assert");
const http = require("node:http");
const { server } = require("../server.js");
const metrics = require("../metrics.js");

const get = (port, path, headers = {}) =>
  new Promise((resolve, reject) => {
    // Raw path: http.get would normalise "//" away from the request line otherwise.
    const req = http.request({ port, host: "127.0.0.1", path, headers, method: "GET" }, (res) => {
      res.resume();
      res.on("end", () => resolve(res));
    });
    req.on("error", reject);
    req.end();
  });

const getBody = (port, path, headers = {}) =>
  new Promise((resolve, reject) => {
    http.get({ port, host: "127.0.0.1", path, headers }, (res) => {
      let body = "";
      res.setEncoding("utf8").on("data", (c) => (body += c)).on("end", () => resolve({ status: res.statusCode, headers: res.headers, body }));
    }).on("error", reject);
  });

test("metrics label escaping", () => {
  assert.strictEqual(metrics.escapeLabel('a\\b"c\nd'), 'a\\\\b\\"c\\nd');
});

test("server", async (t) => {
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const { port } = server.address();
  t.after(() => server.close());

  await t.test("GET // returns 400 and the server stays up", async () => {
    assert.strictEqual((await get(port, "//")).statusCode, 400);
    assert.strictEqual((await get(port, "/")).statusCode, 200);
  });

  await t.test("unknown Host is rejected, allowed hosts pass", async () => {
    assert.strictEqual((await get(port, "/", { Host: "evil.example.com" })).statusCode, 403);
    assert.strictEqual((await get(port, "/", { Host: "homepi.tail2970c8.ts.net:3000" })).statusCode, 200);
    assert.strictEqual((await get(port, "/", { Host: "[::1]:3000" })).statusCode, 200);
    process.env.ALLOWED_HOSTS = "deck.example.com";
    assert.strictEqual((await get(port, "/", { Host: "deck.example.com" })).statusCode, 200);
    delete process.env.ALLOWED_HOSTS;
  });

  await t.test("HOMEDECK_TOKEN enforces auth via header, cookie or ?token=", async () => {
    process.env.HOMEDECK_TOKEN = "s3cret";
    assert.strictEqual((await get(port, "/")).statusCode, 401);
    assert.strictEqual((await get(port, "/", { Authorization: "Bearer wrong" })).statusCode, 401);
    assert.strictEqual((await get(port, "/", { Authorization: "Bearer s3cret" })).statusCode, 200);
    assert.strictEqual((await get(port, "/", { Cookie: "homedeck_token=s3cret" })).statusCode, 200);
    const login = await get(port, "/?token=s3cret");
    assert.strictEqual(login.statusCode, 302);
    assert.match(login.headers["set-cookie"][0], /^homedeck_token=s3cret; HttpOnly/);
    // Lax + Max-Age: the cookie must survive a link from project-hub and a browser restart.
    assert.match(login.headers["set-cookie"][0], /SameSite=Lax; Max-Age=31536000/);
    delete process.env.HOMEDECK_TOKEN;
  });

  await t.test("/healthz works without the token but still checks Host", async () => {
    process.env.HOMEDECK_TOKEN = "s3cret";
    const ok = await getBody(port, "/healthz");
    assert.strictEqual(ok.status, 200);
    assert.deepStrictEqual(JSON.parse(ok.body), { status: "ok" });
    assert.strictEqual((await get(port, "/healthz", { Host: "evil.example.com" })).statusCode, 403);
    delete process.env.HOMEDECK_TOKEN;
  });

  await t.test("/metrics needs the token when set and counts requests with bounded routes", async () => {
    process.env.HOMEDECK_TOKEN = "s3cret";
    assert.strictEqual((await get(port, "/metrics")).statusCode, 401);
    await get(port, "/random-path-12345", { Authorization: "Bearer s3cret" });
    const res = await getBody(port, "/metrics", { Authorization: "Bearer s3cret" });
    assert.strictEqual(res.status, 200);
    assert.match(res.headers["content-type"], /^text\/plain; version=0\.0\.4/);
    assert.match(res.body, /homedeck_http_requests_total\{route="other",method="GET",status="404"\} \d+/);
    assert.match(res.body, /homedeck_http_request_duration_seconds_bucket\{route="other",le="\+Inf"\}/);
    assert.match(res.body, /homedeck_build_info\{version="[^"]+"\} 1/);
    assert.ok(!res.body.includes("random-path-12345"));
    delete process.env.HOMEDECK_TOKEN;
  });
});
