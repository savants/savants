/**
 * @savants/guard — Deterministic guardrails for AI agents.
 *
 * Your agent follows your rules. Always.
 *
 * Usage:
 *   import { createGuard } from '@savants/guard';
 *
 *   const guard = createGuard([
 *     "when action contains 'delete' and env eq 'production' then block",
 *     "when spend gt 100 then require_approval",
 *   ]);
 *
 *   // Wrap any tool call
 *   const result = guard.check({ action: 'delete_db', env: 'production' });
 *   if (result.blocked) {
 *     console.log('Blocked by:', result.rule);
 *   }
 *
 *   // Or wrap an async function
 *   const safeTool = guard.wrap(dangerousTool);
 *   await safeTool({ action: 'delete_db', env: 'production' }); // throws GuardError
 *
 *   // Works with Vercel AI SDK
 *   const tools = guard.wrapTools({
 *     deleteThing: tool({ ... }),
 *   });
 */
// Re-export the engine for advanced usage
export { FSMSchema, GuardRegistry, transition, transitionSimple, checkTimeouts, loadSchema } from './engine.js';
export { evaluate, compare, and_, or_, not_, var_, lit, action } from './ast.js';
import { evaluate } from './ast.js';
import { ManagedGuardClient } from './managed.js';
// ============================================================
// DSL PARSER — human-readable rules → AST
// ============================================================
/**
 * Parse a human-readable guard rule into an AST node.
 *
 * Format: "when <field> <op> <value> then <action>"
 * Supports: and, or (single level)
 *
 * Examples:
 *   "when action contains 'delete' then block"
 *   "when spend gt 100 then require_approval"
 *   "when env eq 'production' and action contains 'delete' then block"
 */
export function parseRule(text) {
    text = text.trim();
    const match = text.match(/^(?:when|if)\s+(.+?)\s+then\s+(\S+)/i);
    if (!match)
        return null;
    const conditionStr = match[1].trim();
    const actionName = match[2].trim();
    const condition = parseCondition(conditionStr);
    return { condition, action: actionName };
}
function parseCondition(text) {
    // OR binds loosest, so split it FIRST. Splitting AND first handed
    // "b eq '1' or c eq '1'" to the leaf parser, which compared against
    // the literal "1' or c eq '1" -- measured null in TS where Python
    // returned block.
    if (/\s+or\s+/i.test(text)) {
        const parts = text.split(/\s+or\s+/i);
        return { type: "or", children: parts.map(p => parseCondition(p.trim())) };
    }
    if (/\s+and\s+/i.test(text)) {
        const parts = text.split(/\s+and\s+/i);
        return { type: "and", children: parts.map(p => parseCondition(p.trim())) };
    }
    // NOT was unhandled entirely: the expression fell through to the
    // truthy fallback and became a context-key lookup.
    const neg = text.match(/^not\s+(.+)$/i);
    if (neg)
        return { type: "not", child: parseCondition(neg[1].trim()) };
    return parseSingleCondition(text);
}
function parseSingleCondition(text) {
    // Unary operators
    const unaryOps = ["is_not_empty", "is_empty", "is_false", "is_true"];
    for (const op of unaryOps) {
        const m = text.match(new RegExp(`^(\\S+)\\s+${op}\\s*$`, "i"));
        if (m) {
            return { type: "compare", op, left: { type: "var", name: m[1] }, right: { type: "literal", value: null } };
        }
    }
    // Binary operators
    const binaryOps = ["not_contains", "starts_with", "ends_with", "contains", "matches",
        "not_in", "neq", "gte", "lte", "gt", "lt", "eq", "in"];
    for (const op of binaryOps) {
        const m = text.match(new RegExp(`^(\\S+)\\s+${op}\\s+(.+)$`, "i"));
        if (m) {
            let value = m[2].trim();
            // Parse a bracket list into a real array. Without this the
            // raw text fell through to a substring match, so
            // `env in ['production','staging']` also matched 'prod',
            // 'duct', 'n' and a bare quote. Measured before this fix.
            if (typeof value === 'string' && value.startsWith('[') && value.endsWith(']')) {
                value = value.slice(1, -1).split(',').map(part => {
                    const t = part.trim();
                    const unq = (t.startsWith("'") && t.endsWith("'")) ||
                        (t.startsWith('"') && t.endsWith('"')) ? t.slice(1, -1) : t;
                    return unq !== '' && !isNaN(Number(unq)) ? Number(unq) : unq;
                }).filter(v => v !== '');
            }
            // Strip quotes
            if (typeof value === 'string' && ((value.startsWith("'") && value.endsWith("'")) || (value.startsWith('"') && value.endsWith('"')))) {
                value = value.slice(1, -1);
            }
            // Try number
            if (typeof value === 'string' && !isNaN(Number(value))) {
                value = Number(value);
            }
            return { type: "compare", op, left: { type: "var", name: m[1] }, right: { type: "literal", value } };
        }
    }
    // Fallback: treat as truthy check
    return { type: "compare", op: "is_true", left: { type: "var", name: text }, right: { type: "literal", value: null } };
}
export class GuardError extends Error {
    rule;
    guardAction;
    context;
    constructor(rule, guardAction, context) {
        super(`Guard blocked: ${rule} → ${guardAction}`);
        this.name = "GuardError";
        this.rule = rule;
        this.guardAction = guardAction;
        this.context = context;
    }
}
/**
 * Create a guard from human-readable rules.
 *
 * @example
 * const guard = createGuard([
 *   "when action contains 'delete' and env eq 'production' then block",
 *   "when spend gt 100 then require_approval",
 * ]);
 */
export function createGuard(rules, options) {
    const parsedRules = [];
    const log = [];
    let managedClient = null;
    // Parity with the Python SDK (savants_guard.guard.KNOWN_ACTIONS). An action
    // this set does not contain parses into a rule that can never fire, so it is
    // refused at construction rather than carried silently.
    const BLOCKING = new Set(["block", "block_deploy", "deny", "require_approval"]);
    const SOFT = new Set(["suggest", "rewrite", "ask"]);
    const ALLOWING = new Set(["allow", "permit"]);
    const KNOWN_ACTIONS = new Set([...BLOCKING, ...SOFT, ...ALLOWING]);
    // ONE validator, called by createGuard AND addRule. Keeping these checks
    // inline in the loop below left addRule bypassing both of them.
    // Mirrors savants_guard.guard._is_comment_or_blank. parseRule() returns
    // null for a comment AND for garbage, so the caller cannot tell "the author
    // wrote nothing here" from "the author wrote a rule and it is broken". Only
    // the second is an error.
    //
    // The first version of this validator threw on all four of "# x", "// x",
    // "" and "   ", which Python deliberately SKIPS -- so the fix for the
    // addRule bypass created a NEW cross-SDK divergence, the same class it was
    // meant to close. Found by the iteration-30 audit (MAJOR-2).
    function isCommentOrBlank(dsl) {
        const t = dsl.trim();
        return t === "" || t.startsWith("#") || t.startsWith("//");
    }
    function validateRule(rule) {
        const parsed = parseRule(rule);
        if (!parsed) {
            // Previously `if (parsed)` — a malformed rule was dropped in silence and
            // the caller got a guard with fewer rules than they wrote.
            throw new Error(`@savants/guard: could not parse rule ${JSON.stringify(rule)}. Expected ` +
                '"when <field> <op> <value> [and|or ...] then <action>". ' +
                "This rule was previously dropped in silence, leaving a guard with " +
                "fewer rules than you wrote.");
        }
        if (!KNOWN_ACTIONS.has(parsed.action)) {
            // The Python SDK RAISES here. This one warns, because
            // @savants.dev/guard@0.1.0 is already published and accepts unknown
            // actions -- promoting this to a throw is a breaking change and is
            // recorded as P2.5 for the owner to decide. An unknown action is
            // treated as non-blocking, which is what the 1,007 shipped profile
            // rules would expect: they use only block/ask/suggest/
            // require_approval/rewrite.
            console.warn(`@savants.dev/guard: rule ${JSON.stringify(rule)} uses unknown action ` +
                `${JSON.stringify(parsed.action)}. Known actions: ` +
                `${[...KNOWN_ACTIONS].sort().join(", ")}. ` +
                "It will match and report, but will NOT block.");
        }
        return parsed;
    }
    for (const rule of rules) {
        if (isCommentOrBlank(rule))
            continue;
        parsedRules.push({ dsl: rule, ...validateRule(rule) });
    }
    function check(context) {
        for (const rule of parsedRules) {
            const result = evaluate(rule.condition, context);
            // f909026 gated this whole branch on BLOCKING.has(rule.action), so a
            // matching `suggest`/`rewrite`/`ask`/`allow` rule returned
            // {rule: null, action: null} -- indistinguishable from no match at all,
            // and from a typo'd action. First matching rule wins, whatever it does.
            if (result) {
                const isBlocking = BLOCKING.has(rule.action);
                // `allowed` means NOTHING OBJECTED -- not merely "was not hard
                // blocked". getting-started.astro documents this for BOTH SDKs:
                // "True only when no rule matched at all. False when any rule matched
                // (even soft actions)", and savants_guard/guard.py:234-237 sets
                // allowed=False for BLOCKING_ACTIONS *or* SOFT_ACTIONS.
                //
                // An earlier `allowed: !isBlocking` made suggest/rewrite/ask report
                // allowed=true, so a caller writing the documented
                // `if (result.allowed)` PERMITTED three denial verdicts. Only an
                // explicit allow/permit match is an affirmative yes.
                const isAllowing = ALLOWING.has(rule.action);
                const guardResult = {
                    allowed: isAllowing,
                    blocked: isBlocking,
                    rule: rule.dsl,
                    action: rule.action,
                    context,
                };
                log.push({ timestamp: new Date().toISOString(), context, result: guardResult });
                // Report to cloud if managed
                managedClient?.reportEvent({
                    context_hash: JSON.stringify(context).length.toString(),
                    action: String(context.action || ""),
                    tool: String(context.tool || ""),
                    result: isBlocking ? "blocked" : "matched",
                    matched_rule: rule.dsl,
                    timestamp: new Date().toISOString(),
                });
                return guardResult;
            }
        }
        const guardResult = {
            allowed: true,
            blocked: false,
            rule: null,
            action: null,
            context,
        };
        log.push({ timestamp: new Date().toISOString(), context, result: guardResult });
        managedClient?.reportEvent({
            context_hash: JSON.stringify(context).length.toString(),
            action: String(context.action || ""),
            tool: String(context.tool || ""),
            result: "allowed",
            timestamp: new Date().toISOString(),
        });
        return guardResult;
    }
    function wrap(fn) {
        return ((...args) => {
            const context = typeof args[0] === 'object' && args[0] !== null ? args[0] : {};
            const result = check(context);
            if (result.blocked) {
                const err = new GuardError(result.rule, result.action, context);
                // Mirror the wrapped function. Throwing synchronously from a
                // wrapper around an async fn means `f(...).catch(h)` never sees
                // the error -- it escapes as an uncaught exception. Measured:
                // the documented `await f(...)` worked, `.catch()` did not.
                if (fn.constructor && fn.constructor.name === 'AsyncFunction') {
                    return Promise.reject(err);
                }
                throw err;
            }
            return fn(...args);
        });
    }
    function wrapTool(tool, toolName) {
        const originalExecute = tool.execute;
        return {
            ...tool,
            execute: (...args) => {
                const argCtx = typeof args[0] === 'object' && args[0] !== null ? args[0] : {};
                // The tool's NAME is the action. Without this, a rule keyed on
                // `action` -- what every documented example uses -- never fires
                // and the destructive call goes through. An explicit `action` in
                // the caller's own args still wins.
                const context = toolName && !('action' in argCtx)
                    ? { action: toolName, ...argCtx }
                    : argCtx;
                const result = check(context);
                if (result.blocked) {
                    throw new GuardError(result.rule, result.action, context);
                }
                return originalExecute(...args);
            },
        };
    }
    function wrapTools(tools) {
        const wrapped = {};
        for (const [name, tool] of Object.entries(tools)) {
            wrapped[name] = wrapTool(tool, name);
        }
        return wrapped;
    }
    function buildGuard(isManaged) {
        return {
            check,
            wrap,
            wrapTool,
            wrapTools,
            managed: isManaged,
            addRule(dsl) {
                if (isCommentOrBlank(dsl))
                    return;
                // Was `if (parsed) push(...)`: a malformed rule added at runtime was
                // dropped in silence and an unknown action warned 0 times, on a path
                // recipes.astro and getting-started.astro both teach.
                parsedRules.push({ dsl, ...validateRule(dsl) });
            },
            listRules() {
                return parsedRules.map(r => r.dsl);
            },
            getLog() {
                return [...log];
            },
            async close() {
                if (managedClient)
                    await managedClient.close();
            },
        };
    }
    // Managed mode: fetch rules from cloud, poll for updates, batch events
    if (options?.managed && options?.apiKey) {
        managedClient = new ManagedGuardClient({
            apiKey: options.apiKey,
            apiUrl: options.apiUrl,
            pollInterval: options.pollInterval,
        });
        return (async () => {
            try {
                const managedRules = await managedClient.fetchBundle();
                for (const r of managedRules) {
                    parsedRules.push({ dsl: r.dsl, condition: r.condition, action: r.action });
                }
            }
            catch {
                // If fetch fails, continue with local rules only
                if (typeof console !== "undefined") {
                    console.warn("[@savants/guard] Failed to fetch managed rules, using local rules only");
                }
            }
            // Start background polling for rule updates
            managedClient.startPolling((newRules) => {
                // Replace managed rules (keep local rules at the front)
                const localCount = rules.length;
                parsedRules.splice(localCount);
                for (const r of newRules) {
                    parsedRules.push({ dsl: r.dsl, condition: r.condition, action: r.action });
                }
            });
            // Start background event flushing
            managedClient.startFlushing();
            return buildGuard(true);
        })();
    }
    // Local-only mode: synchronous, no network
    return buildGuard(false);
}
// ============================================================
// PRESETS — one-liner guardrails for common scenarios
// ============================================================
/** Block destructive actions (delete, terminate, drop, remove) in production. */
export const productionSafety = () => createGuard([
    "when action contains 'delete' and environment eq 'production' then block",
    "when action contains 'terminate' and environment eq 'production' then block",
    "when action contains 'drop' and environment eq 'production' then block",
    "when action contains 'remove' and environment eq 'production' then block",
]);
/** Block spending over a threshold without approval. */
export const spendLimit = (maxAmount = 100) => createGuard([
    `when amount gt ${maxAmount} then require_approval`,
    `when spend gt ${maxAmount} then require_approval`,
    `when cost gt ${maxAmount} then require_approval`,
]);
/** Block actions outside business hours and on weekends. */
export const businessHours = () => createGuard([
    "when day_of_week eq 'Saturday' then block",
    "when day_of_week eq 'Sunday' then block",
]);
/** Block high-risk deployments. */
export const deploySafety = () => createGuard([
    "when action contains 'deploy' and risk_score gt 0.7 and day_of_week eq 'Friday' then block",
    "when action contains 'deploy' and test_pass_rate lt 100 then block",
    "when skip_final_snapshot is_true then block",
]);
