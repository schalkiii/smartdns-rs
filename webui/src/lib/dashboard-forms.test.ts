import assert from "node:assert/strict";
import test from "node:test";

import {
  buildConfigLineDelete,
  buildConfigLineMutation,
  buildSubscriptionCreate,
  buildSubscriptionUpdate,
  parseOptionalInterval,
  summarizeDomainSets,
} from "./dashboard-forms.ts";

test("buildConfigLineMutation trims add payload and drops blank comment", () => {
  const payload = buildConfigLineMutation("server", {
    mode: "add",
    key: "server",
    value: " 223.5.5.5 ",
    comment: "   ",
  });

  assert.deepEqual(payload, {
    family: "server",
    action: "add",
    key: "server",
    value: "223.5.5.5",
    index: undefined,
    comment: null,
  });
});

test("buildConfigLineMutation keeps edit index and trims comment", () => {
  const payload = buildConfigLineMutation("address", {
    mode: "edit",
    index: 7,
    key: "address",
    value: " /example.com/1.2.3.4 ",
    comment: "  local rule  ",
  });

  assert.deepEqual(payload, {
    family: "address",
    action: "update",
    key: "address",
    value: "/example.com/1.2.3.4",
    index: 7,
    comment: "local rule",
  });
});

test("buildConfigLineDelete sends only the row identity", () => {
  assert.deepEqual(
    buildConfigLineDelete("nameserver", { index: 3, key: "nameserver" }),
    {
      family: "nameserver",
      action: "delete",
      key: "nameserver",
      index: 3,
    }
  );
});

test("buildSubscriptionCreate normalizes fields and optional interval", () => {
  assert.deepEqual(
    buildSubscriptionCreate({
      name: " ads ",
      url: " https://example.com/ads.txt ",
      contentType: "adblock",
      interval: " 86400 ",
    }),
    {
      name: "ads",
      url: "https://example.com/ads.txt",
      content_type: "adblock",
      interval: 86400,
    }
  );

  assert.equal(
    buildSubscriptionCreate({
      name: "ads",
      url: "https://example.com/ads.txt",
      contentType: "list",
      interval: "",
    }).interval,
    null
  );
});

test("parseOptionalInterval rejects blank, non-numeric and fractional input", () => {
  assert.equal(parseOptionalInterval(""), null);
  assert.equal(parseOptionalInterval("   "), null);
  assert.equal(parseOptionalInterval("abc"), null);
  assert.equal(parseOptionalInterval("1.5"), null);
  assert.equal(parseOptionalInterval("0"), 0);
  assert.equal(parseOptionalInterval("3600"), 3600);
});

test("buildSubscriptionUpdate trims URL and reuses the target name", () => {
  assert.deepEqual(
    buildSubscriptionUpdate("ads", { url: " https://example.com/new.txt ", interval: "" }),
    {
      name: "ads",
      url: "https://example.com/new.txt",
      interval: null,
    }
  );
});

test("summarizeDomainSets handles missing data and sums both counters", () => {
  assert.deepEqual(summarizeDomainSets(undefined), { rules: 0, allows: 0 });
  assert.deepEqual(summarizeDomainSets([]), { rules: 0, allows: 0 });
  assert.deepEqual(
    summarizeDomainSets([
      { rule_count: 120, allow_count: 3 },
      { rule_count: 8, allow_count: 2 },
    ]),
    { rules: 128, allows: 5 }
  );
});
