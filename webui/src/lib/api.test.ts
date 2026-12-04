import { test } from "node:test";
import assert from "node:assert/strict";
import {
  apiDelete,
  apiGet,
  apiPost,
  apiPut,
  buildQueryLogPath,
} from "./api.ts";

test("apiGet 返回 JSON，并只以路径调用 fetch", async () => {
  let seenPath = "";
  let seenInit: RequestInit | undefined;

  const result = await apiGet<{ ok: boolean }>("/api/test", async (path, init) => {
    seenPath = String(path);
    seenInit = init;
    return Response.json({ ok: true });
  });

  assert.deepEqual(result, { ok: true });
  assert.equal(seenPath, "/api/test");
  assert.equal(seenInit, undefined);
});

test("apiGet 失败时优先使用响应正文", async () => {
  await assert.rejects(
    apiGet("/api/test", async () => new Response("upstream exploded", { status: 502 })),
    /upstream exploded/
  );
});

test("响应正文为空时回退到状态码与状态文本", async () => {
  await assert.rejects(
    apiGet(
      "/api/test",
      async () =>
        new Response("", {
          status: 500,
          statusText: "Internal Server Error",
        })
    ),
    /API error: 500 Internal Server Error/
  );
});

test("apiPost 序列化 JSON，201 不读取响应体", async () => {
  let seenInit: RequestInit | undefined;

  const result = await apiPost<void>(
    "/api/domain-sets",
    { name: "test", url: "https://example.com/list.txt" },
    async (_path, init) => {
      seenInit = init;
      return new Response(null, { status: 201 });
    }
  );

  assert.equal(result, undefined);
  assert.equal(seenInit?.method, "POST");
  assert.equal(
    (seenInit?.headers as Record<string, string>)["Content-Type"],
    "application/json"
  );
  assert.deepEqual(JSON.parse(String(seenInit?.body)), {
    name: "test",
    url: "https://example.com/list.txt",
  });
});

test("apiDelete 204 返回 undefined，并带上删除条件", async () => {
  let seenBody = "";

  const result = await apiDelete<void>(
    "/api/addresses",
    { domain: "example.com" },
    async (_path, init) => {
      seenBody = String(init?.body);
      return new Response(null, { status: 204 });
    }
  );

  assert.equal(result, undefined);
  assert.deepEqual(JSON.parse(seenBody), { domain: "example.com" });
});

test("apiPut 200 解析响应 JSON", async () => {
  const result = await apiPut<{ updated: number }>(
    "/api/config/options",
    { options: { cache_size: "65536" } },
    async () => Response.json({ updated: 1 })
  );

  assert.deepEqual(result, { updated: 1 });
});

test("查询日志路径按参数拼接并编码", () => {
  assert.equal(buildQueryLogPath(), "/api/query-log");
  assert.equal(
    buildQueryLogPath({
      limit: 0,
      offset: 20,
      domain: "a b&c",
      client: "::1",
      qtype: "A",
    }),
    "/api/query-log?limit=0&offset=20&domain=a+b%26c&client=%3A%3A1&qtype=A"
  );
  assert.equal(
    buildQueryLogPath({ domain: "", client: "", qtype: "" }),
    "/api/query-log"
  );
});
