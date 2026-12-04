// Dashboard 表单的纯数据转换：组件只负责输入框状态，提交/统计规则放在这里，
// 这样 node:test 不需要 DOM 依赖也能覆盖组件交互产生的请求体和计数。

import type {
  ConfigLineEntry,
  CreateDomainSetInput,
  DomainSetEntry,
  MutateConfigLineInput,
} from "./api";

export interface ConfigLineDraft {
  mode: "add" | "edit";
  index?: number;
  key: string;
  value: string;
  comment: string;
}

export function buildConfigLineMutation(
  family: string,
  draft: ConfigLineDraft
): MutateConfigLineInput {
  return {
    family,
    action: draft.mode === "add" ? "add" : "update",
    key: draft.key,
    value: draft.value.trim(),
    index: draft.index,
    comment: draft.comment.trim() || null,
  };
}

export function buildConfigLineDelete(
  family: string,
  entry: Pick<ConfigLineEntry, "key" | "index">
): MutateConfigLineInput {
  return {
    family,
    action: "delete",
    key: entry.key,
    index: entry.index,
  };
}

export interface SubscriptionDraft {
  name: string;
  url: string;
  contentType: string;
  interval: string;
}

export function parseOptionalInterval(raw: string): number | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const value = Number(trimmed);
  return Number.isSafeInteger(value) && value >= 0 ? value : null;
}

export function buildSubscriptionCreate(
  draft: SubscriptionDraft
): CreateDomainSetInput {
  return {
    name: draft.name.trim(),
    url: draft.url.trim(),
    content_type: draft.contentType,
    interval: parseOptionalInterval(draft.interval),
  };
}

export interface SubscriptionUpdatePayload {
  name: string;
  url: string;
  interval: number | null;
}

export function buildSubscriptionUpdate(
  name: string,
  draft: Pick<SubscriptionDraft, "url" | "interval">
): SubscriptionUpdatePayload {
  return {
    name,
    url: draft.url.trim(),
    interval: parseOptionalInterval(draft.interval),
  };
}

export function summarizeDomainSets(
  sets: ReadonlyArray<Pick<DomainSetEntry, "rule_count" | "allow_count">> | undefined
): { rules: number; allows: number } {
  let rules = 0;
  let allows = 0;
  for (const set of sets ?? []) {
    rules += set.rule_count;
    allows += set.allow_count;
  }
  return { rules, allows };
}
