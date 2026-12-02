/**
 * Website Code Example Tests
 *
 * Every code example shown on savants.dev docs is tested here.
 * If a developer copies code from our website, it MUST work.
 * If any of these fail, the website is lying.
 */

import { describe, it, expect } from "vitest";
import {
  createGuard, GuardError,
  productionSafety, spendLimit, businessHours, deploySafety,
  parseRule,
} from "../index.js";

// ============================================================
// GETTING STARTED PAGE — /docs/getting-started
// ============================================================

describe("Website: Getting Started examples", () => {
  it("Install + first guardrail", () => {
    // From: "Add your first guardrail" section
    const guard = createGuard([
      "when action contains 'delete' and env eq 'production' then block",
      "when spend gt 100 then require_approval",
    ]);
    expect(guard).toBeDefined();
    expect(guard.listRules()).toHaveLength(2);
  });

  it("Check an action", () => {
    // From: "Check an action" section
    const guard = createGuard([
      "when action contains 'delete' and env eq 'production' then block",
    ]);
    const result = guard.check({
      action: "delete_database",
      env: "production",
    });
    expect(result.blocked).toBe(true);
    expect(result.rule).toContain("delete");
    expect(result.action).toBe("block");
  });

  it("productionSafety preset", () => {
    // From: "Or use a preset" section
    const guard = productionSafety();
    // Blocks delete, terminate, drop, remove in production
    expect(guard.check({ action: "delete_db", environment: "production" }).blocked).toBe(true);
    // Allows everything in staging/dev
    expect(guard.check({ action: "delete_db", environment: "staging" }).allowed).toBe(true);
    // Allows read-only actions anywhere
    expect(guard.check({ action: "read_logs", environment: "production" }).allowed).toBe(true);
  });

  it("Wrap AI tools", () => {
    // From: "Wrap your AI tools" section
    const guard = createGuard([
      "when action contains 'delete' and env eq 'production' then block",
    ]);
    const safeTools = guard.wrapTools({
      deleteUser: {
        description: "Delete a user",
        execute: async ({ userId }: { userId: string }) => ({ deleted: userId }),
      },
    });
    // LLM calls deleteUser → GuardError thrown BEFORE execute()
    expect(() =>
      safeTools.deleteUser.execute({ userId: "123", action: "delete_user", env: "production" } as any)
    ).toThrow(GuardError);
  });

  it("Test a guard", () => {
    // From: "Test a guard" section
    const guard = createGuard(["when spend gt 100 then block"]);
    expect(guard.check({ spend: 150 }).blocked).toBe(true);
    expect(guard.check({ spend: 50 }).allowed).toBe(true);
  });
});

// ============================================================
// GUARD DSL PAGE — /docs/guard-dsl
// ============================================================

describe("Website: Guard DSL examples", () => {
  it("Syntax example", () => {
    // From: "Examples" section
    const examples = [
      "when action contains 'delete' and env eq 'production' then block",
      "when spend gt 100 then require_approval",
      "when cpu_pct gt 90 then alert",
      "when message contains 'urgent' then escalate",
      "when day_of_week eq 'Friday' and risk gt 0.7 then block_deploy",
    ];
    for (const rule of examples) {
      const parsed = parseRule(rule);
      expect(parsed).not.toBeNull();
      expect(parsed!.action).toBeTruthy();
    }
  });

  // ONE GUARD PER OPERATOR, asserting the SPECIFIC rule that must match.
  //
  // This block used to build all 13 rules in a single guard and assert only
  // `.rule).not.toBeNull()`. That is satisfied by ANY matching rule, and
  // `when role neq 'admin'` matches almost every context (an absent field is
  // != 'admin'), so a probe meant for `starts_with` fell through to it.
  // Measured: breaking starts_with / ends_with / is_empty / is_false /
  // not_contains / lte / gte individually left the suite 62/62 GREEN. The
  // queue claimed "the operator tests still bite" on the strength of 8 reds
  // that were all unrelated hard-block tests.
  const OPERATORS: [string, string, Record<string, unknown>][] = [
    ["eq",           "when status eq 'active' then match",        { status: "active" }],
    ["neq",          "when role neq 'admin' then match",          { role: "user" }],
    ["gt",           "when spend gt 100 then match",              { spend: 200 }],
    ["gte",          "when score gte 650 then match",             { score: 700 }],
    ["lt",           "when age lt 18 then match",                 { age: 15 }],
    ["lte",          "when risk lte 0.5 then match",              { risk: 0.3 }],
    ["contains",     "when msg contains 'urgent' then match",     { msg: "this is urgent" }],
    ["not_contains", "when email not_contains 'spam' then match", { email: "hello@test.com" }],
    ["starts_with",  "when tool starts_with 'send_' then match",  { tool: "send_email" }],
    ["ends_with",    "when file ends_with '.sql' then match",     { file: "data.sql" }],
    ["is_true",      "when approved is_true then match",          { approved: true }],
    ["is_false",     "when blocked is_false then match",          { blocked: false }],
    ["is_empty",     "when notes is_empty then match",            { notes: "" }],
  ];

  it.each(OPERATORS)("operator %s fires on its own rule", (_op, dsl, ctx) => {
    const guard = createGuard([dsl]) as any;      // one rule, nothing to fall through to
    expect(guard.check(ctx).rule).toBe(dsl);
  });

  it("every operator in the documented table is covered here", () => {
    // A list that silently shrinks and a working suite look identical.
    expect(OPERATORS).toHaveLength(13);
    expect(new Set(OPERATORS.map(([op]) => op)).size).toBe(13);
  });

  it("AND combinator", () => {
    // From: "Logical Combinators" section
    const guard = createGuard([
      "when role eq 'admin' and mfa is_true and ip_allowed is_true then allow",
    ]);
    expect(guard.check({ role: "admin", mfa: true, ip_allowed: true }).rule).not.toBeNull();
    expect(guard.check({ role: "admin", mfa: false, ip_allowed: true }).allowed).toBe(true);
  });

  it("OR combinator", () => {
    const guard = createGuard([
      "when env eq 'staging' or env eq 'development' then allow_deploy",
    ]);
    expect(guard.check({ env: "staging" }).rule).not.toBeNull();
    expect(guard.check({ env: "development" }).rule).not.toBeNull();
    expect(guard.check({ env: "production" }).allowed).toBe(true);
  });

  it("Using in code example", () => {
    // From: "Using in code" section
    const guard = createGuard([
      "when action contains 'delete' and env eq 'production' then block",
      "when spend gt 100 then require_approval",
    ]);
    const result = guard.check({ action: "delete_db", env: "production" });
    expect(result.blocked).toBe(true);
    expect(result.rule).toContain("delete");
    expect(result.action).toBe("block");
  });
});

// ============================================================
// RECIPES PAGE — /docs/recipes
// ============================================================

describe("Website: Recipes examples", () => {
  it("Recipe 1: Protect your database", () => {
    const guard = productionSafety();
    const safeDb = guard.wrap((params: any) => `executed: ${params.action}`);

    expect(safeDb({ action: "select_users", environment: "production" })).toBe("executed: select_users");
    expect(() => safeDb({ action: "delete_table", environment: "production" })).toThrow(GuardError);
  });

  it("Recipe 2: Guard Vercel AI SDK tools", () => {
    const guard = createGuard([
      "when action contains 'delete' and env eq 'production' then block",
      "when action contains 'send_email' and recipient_count gt 10 then block",
    ]);
    const tools = guard.wrapTools({
      deleteUser: {
        description: "Delete a user",
        execute: async ({ userId }: any) => ({ deleted: userId }),
      },
    });
    expect(() =>
      tools.deleteUser.execute({ userId: "123", action: "delete_user", env: "production" })
    ).toThrow(GuardError);
  });

  it("Recipe 3: Spend limits", () => {
    const guard = spendLimit(25);
    expect(guard.check({ amount: 5.99, item: "eggs" }).allowed).toBe(true);
    expect(guard.check({ amount: 31.43, item: "eggs with delivery" }).blocked).toBe(true);
  });

  it("Recipe 4: No deploys on Friday", () => {
    const guard = createGuard([
      "when action contains 'deploy' and day_of_week eq 'Friday' and risk_score gt 0.7 then block",
      "when action contains 'deploy' and test_pass_rate lt 100 then block",
    ]);
    expect(guard.check({
      action: "deploy_to_production",
      day_of_week: "Friday",
      risk_score: 0.85,
      test_pass_rate: 100,
    }).blocked).toBe(true);

    expect(guard.check({
      action: "deploy_to_production",
      day_of_week: "Monday",
      risk_score: 0.3,
      test_pass_rate: 100,
    }).allowed).toBe(true);
  });

  it("Recipe 5: Audit trail", () => {
    const guard = createGuard([
      "when action contains 'delete' then block",
      "when action contains 'send' then log",
    ]);
    guard.check({ action: "delete_user", user_id: "123" });
    guard.check({ action: "send_email", to: "ceo@company.com" });
    guard.check({ action: "read_report" });

    const log = guard.getLog();
    expect(log).toHaveLength(3);
    // `delete` -> block: blocked. `send` -> log: a logging action RECORDS and
    // must not block, so it matches with blocked=false. (This asserted
    // blocked=true while any matching rule blocked regardless of its action.)
    expect(log[0].result.blocked).toBe(true);
    expect(log[1].result.rule).not.toBeNull();
    expect(log[1].result.blocked).toBe(false);
    expect(log[2].result.allowed).toBe(true);
    expect(log[2].result.rule).toBeNull();
  });

  it("Recipe 6: Custom rules at runtime", () => {
    const guard = productionSafety();
    guard.addRule("when department eq 'finance' and amount gt 10000 then require_cfo_approval");
    guard.addRule("when data_classification eq 'pii' and action contains 'export' then block");

    const rules = guard.listRules();
    expect(rules.length).toBeGreaterThanOrEqual(6); // 4 preset + 2 custom
    expect(rules.some(r => r.includes("finance"))).toBe(true);
    expect(rules.some(r => r.includes("pii"))).toBe(true);
  });
});

// ============================================================
// PRICING PAGE — guarantee claims
// ============================================================

describe("Website: Pricing guarantee claims", () => {
  it("Guards can't be bypassed with empty context", () => {
    const guard = createGuard(["when authorized is_true then allow"]);
    expect(guard.check({}).allowed).toBe(true); // No rule matches when authorized is undefined
  });

  it("productionSafety blocks all 4 destructive patterns", () => {
    const guard = productionSafety();
    expect(guard.check({ action: "delete_db", environment: "production" }).blocked).toBe(true);
    expect(guard.check({ action: "terminate_instance", environment: "production" }).blocked).toBe(true);
    expect(guard.check({ action: "drop_table", environment: "production" }).blocked).toBe(true);
    expect(guard.check({ action: "remove_role", environment: "production" }).blocked).toBe(true);
  });

  it("Pocket OS scenario blocked", () => {
    const guard = productionSafety();
    expect(guard.check({
      action: "delete_database_volume",
      environment: "production",
    }).blocked).toBe(true);
  });

  it("OpenAI egg purchase blocked", () => {
    const guard = spendLimit(10);
    expect(guard.check({ amount: 31.43, item: "eggs" }).blocked).toBe(true);
  });
});

// ============================================================
// README — npm package README examples
// ============================================================

describe("Website: README examples", () => {
  it("30 seconds to first guardrail", () => {
    const guard = createGuard([
      "when action contains 'delete' and env eq 'production' then block",
      "when spend gt 100 then require_approval",
    ]);
    const r1 = guard.check({ action: "delete_db", env: "production" });
    expect(r1.blocked).toBe(true);
    expect(r1.rule).toContain("delete");
    expect(r1.action).toBe("block");

    const r2 = guard.check({ action: "read_logs", env: "production" });
    expect(r2.allowed).toBe(true);
  });

  it("Wrap any function", () => {
    const guard = createGuard(["when action contains 'delete' then block"]);
    const fn = guard.wrap((ctx: any) => `executed: ${ctx.action}`);
    expect(fn({ action: "read_logs" })).toBe("executed: read_logs");
    expect(() => fn({ action: "delete_db" })).toThrow(GuardError);
  });

  // REGRESSION, 2026-11-23. The website's headline demo (getting-started
  // "Vercel AI SDK", recipes, playground) promises that wrapTools blocks a
  // destructive tool in production. It did not: wrapTool passed args[0]
  // through verbatim, so a rule keyed on `action` never fired. Measured
  // before the fix:
  //   w.deleteDatabase.execute({db:'prod-users-db', env:'production'})
  //     -> "DB prod-users-db DELETED"
  // The page said "BLOCKED. Database safe." A UX reviewer installing from
  // npm found it; no test did.
  describe("wrapTools injects the tool name as the action", () => {
    const rules = ["when action contains 'delete' and env eq 'production' then block"];

    it("blocks a destructive tool with NO action in the context", () => {
      const guard = createGuard(rules) as any;
      const w = guard.wrapTools({
        deleteDatabase: { execute: (a: any) => `DB ${a.db} DELETED` },
      });
      expect(() =>
        w.deleteDatabase.execute({ db: "prod-users-db", env: "production" }),
      ).toThrow(GuardError);
    });

    it("does not block a safe tool in the same environment", () => {
      const guard = createGuard(rules) as any;
      const w = guard.wrapTools({ readUsers: { execute: () => "rows" } });
      expect(w.readUsers.execute({ env: "production" })).toBe("rows");
    });

    it("does not block the destructive tool outside production", () => {
      const guard = createGuard(rules) as any;
      const w = guard.wrapTools({
        deleteDatabase: { execute: (a: any) => `DB ${a.db} DELETED` },
      });
      expect(w.deleteDatabase.execute({ db: "d", env: "dev" })).toBe("DB d DELETED");
    });

    it("lets an explicit action in the caller's args win", () => {
      const guard = createGuard(rules) as any;
      // The tool NAME matches the rule; the caller's own action does NOT.
      // If the caller wins (correct) this is allowed. If the injected name
      // clobbers it, this throws -- which is how this test discriminates
      // the spread order. An earlier version used action:'deleteEverything'
      // and passed under BOTH orders: a blind test.
      const w = guard.wrapTools({
        deleteDatabase: { execute: () => "rows" },
      });
      expect(
        w.deleteDatabase.execute({ action: "read", env: "production" }),
      ).toBe("rows");
    });
  });

  // REGRESSION, 2026-11-23. A docs re-scoring agent found two parser
  // defects that made documented DSL silently never fire in TypeScript
  // while working in Python. Both are the SAME failure as the `env in
  // list` defect fixed earlier: an expression that falls through to the
  // truthy fallback and is looked up as a context KEY.
  describe("operator precedence and NOT (TS parser parity with Python)", () => {
    it("mixes and/or as (a and b) or c", () => {
      // Before: AND split first, so "b eq 1 or c eq 1" reached the leaf
      // parser and compared against the literal "1 or c eq 1" -- the rule
      // could never match. Measured null in TS, block in Python.
      const g = createGuard(["when a eq 1 and b eq 1 or c eq 1 then block"]) as any;
      expect(g.check({ a: 0, b: 0, c: 1 }).action).toBe("block");
      expect(g.check({ a: 1, b: 1, c: 0 }).action).toBe("block");
      expect(g.check({ a: 0, b: 0, c: 0 }).blocked).toBe(false);
    });

    it("honours NOT", () => {
      // Before: no `not` branch at all, so the whole expression became a
      // context-key lookup named "not tool starts_with 'delete'".
      const g = createGuard(["when not tool starts_with 'delete' then allow"]) as any;
      expect(g.check({ tool: "read_file" }).action).toBe("allow");
      expect(g.check({ tool: "delete_db" }).action).toBeNull();
    });

    it("still evaluates plain and / or correctly", () => {
      const a = createGuard(["when env eq 'production' and action contains 'delete' then block"]) as any;
      expect(a.check({ env: "production", action: "delete_db" }).action).toBe("block");
      expect(a.check({ env: "staging", action: "delete_db" }).blocked).toBe(false);
      const o = createGuard(["when env eq 'production' or env eq 'staging' then block"]) as any;
      expect(o.check({ env: "staging" }).action).toBe("block");
      expect(o.check({ env: "dev" }).blocked).toBe(false);
    });
  });

  // REGRESSION, 2026-11-23. /docs/recipes documents `guard.wrap` around an
  // async fn and shows `await safeDb(...)`. That worked -- but wrap threw
  // SYNCHRONOUSLY, so the ordinary `safeDb(...).catch(h)` never saw the
  // error and it escaped as an uncaught exception. Found by a docs
  // reviewer writing a test against the published recipe.
  describe("wrap mirrors the wrapped function's sync/async nature", () => {
    const rules = ["when action contains 'delete' then block"];

    it("rejects (not throws) when wrapping an async function", async () => {
      const guard = createGuard(rules) as any;
      const f = guard.wrap(async () => "ran");
      await expect(f({ action: "delete_db" })).rejects.toBeInstanceOf(GuardError);
    });

    it("still works with await on an async function", async () => {
      const guard = createGuard(rules) as any;
      const f = guard.wrap(async () => "ran");
      let caught: unknown = null;
      try { await f({ action: "delete_db" }); } catch (e) { caught = e; }
      expect(caught).toBeInstanceOf(GuardError);
      expect(await f({ action: "read" })).toBe("ran");
    });

    it("still throws synchronously when wrapping a sync function", () => {
      const guard = createGuard(rules) as any;
      const f = guard.wrap(() => "ran");
      expect(() => f({ action: "delete_db" })).toThrow(GuardError);
      expect(f({ action: "read" })).toBe("ran");
    });
  });

  // REGRESSION, 2026-11-23. /docs/guard-dsl's operator table says `in` is
  // "Membership in list". It was a SUBSTRING match: the bracket list was
  // never parsed into an array, so the raw text fell through to
  // String(b).includes(String(a)). Measured against
  // `when env in ['production','staging'] then block`:
  //   env='prod' BLOCKED, env='duct' BLOCKED, env='n' BLOCKED,
  //   env="'" BLOCKED -- four false positives on a BLOCK rule.
  describe("in / not_in are membership, not substring", () => {
    it("matches only exact members", () => {
      const g = createGuard(["when env in ['production','staging'] then block"]) as any;
      expect(g.check({ env: "production" }).blocked).toBe(true);
      expect(g.check({ env: "staging" }).blocked).toBe(true);
      // Each of these was a false positive before the fix.
      expect(g.check({ env: "prod" }).blocked).toBe(false);
      expect(g.check({ env: "duct" }).blocked).toBe(false);
      expect(g.check({ env: "n" }).blocked).toBe(false);
      expect(g.check({ env: "'" }).blocked).toBe(false);
      expect(g.check({ env: "dev" }).blocked).toBe(false);
    });

    it("inverts correctly for not_in", () => {
      const g = createGuard(["when role not_in ['admin','owner'] then block"]) as any;
      expect(g.check({ role: "admin" }).blocked).toBe(false);
      expect(g.check({ role: "owner" }).blocked).toBe(false);
      expect(g.check({ role: "guest" }).blocked).toBe(true);
    });

    it("handles numeric members", () => {
      const g = createGuard(["when code in [200,201] then allow"]) as any;
      expect(g.check({ code: 200 }).action).toBe("allow");
      expect(g.check({ code: 500 }).action).toBeNull();
    });
  });
});
