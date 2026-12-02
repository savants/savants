//! Regression guard for the 2026-10-29 CRITICAL: the PreToolUse hook executed
//! an attacker-controlled command.
//!
//! A "dry-run preview" feature substituted the verb of a destructive command
//! (`kubectl apply` -> `kubectl diff`) and ran the result through `sh -c` to
//! show the user what would happen. Verb substitution does not neutralise a
//! shell metacharacter, so:
//!
//!     kubectl apply -f x.yaml; touch /tmp/PROOF
//!
//! created the file -- from inside the component whose only job is to decide
//! whether the command may run at all. Reordering it to run after the guard
//! rules was insufficient; the feature was removed.
//!
//! These tests assert on the SOURCE of the hook dispatch path, because the
//! defect was the existence of a shell-out on that path, not a wrong value
//! returned by it. A unit test calling a function that no longer exists cannot
//! fail when someone writes a new one.

const HOOKS_SRC: &str = include_str!("../src/commands/hooks.rs");

/// Strip comments so the long explanatory comment in `hooks.rs` -- which
/// necessarily quotes the forbidden constructs -- can neither satisfy nor trip
/// these assertions. Only real code is examined.
///
/// The first version tracked only `"` and line/block comments. An auditor broke
/// it: a char literal `'"'` toggled the string flag, after which a string
/// containing `/*` opened a phantom block comment that swallowed every
/// following line -- so this was invisible to the scanner:
///
///     fn a() -> char { '"' }
///     fn b() { let _ = std::process::Command::new("sh"); }
///
/// A scanner that can be desynchronised is worse than none, because it reports
/// success. Char literals and raw strings are now handled, and
/// `code_only_is_not_desynchronised` below asserts it on that exact input.
fn code_only(src: &str) -> String {
    let b: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;

    while i < b.len() {
        // Raw string: r"..." / r#"..."# / r##"..."##. No escapes inside, so the
        // terminator is the quote followed by the same number of hashes.
        if b[i] == 'r' && i + 1 < b.len() {
            let mut h = 0usize;
            let mut j = i + 1;
            while j < b.len() && b[j] == '#' {
                h += 1;
                j += 1;
            }
            // Require a preceding non-identifier char so `str` / `our` don't match.
            let prev_ok = i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_');
            if prev_ok && j < b.len() && b[j] == '"' {
                // Keep the contents: a spawn written inside a raw string is
                // still a spawn as far as these assertions are concerned, and
                // dropping it would create a new blind spot.
                out.push_str(&b[i..=j].iter().collect::<String>());
                i = j + 1;
                while i < b.len() {
                    if b[i] == '"' {
                        let mut k = i + 1;
                        let mut seen = 0usize;
                        while k < b.len() && b[k] == '#' && seen < h {
                            seen += 1;
                            k += 1;
                        }
                        if seen == h {
                            out.push_str(&b[i..k].iter().collect::<String>());
                            i = k;
                            break;
                        }
                    }
                    out.push(b[i]);
                    i += 1;
                }
                continue;
            }
        }

        // Char literal: 'x', '\n', '"', '\''. Must be consumed as a unit, or a
        // quote inside one desynchronises the string tracker.
        if b[i] == '\'' {
            let mut j = i + 1;
            if j < b.len() && b[j] == '\\' {
                j += 2; // escape sequence
            } else {
                j += 1;
            }
            if j < b.len() && b[j] == '\'' {
                out.push_str(&b[i..=j].iter().collect::<String>());
                i = j + 1;
                continue;
            }
            // Not a char literal (a lifetime like `'a`); fall through.
        }

        // Normal string literal, honouring backslash escapes.
        if b[i] == '"' {
            out.push(b[i]);
            i += 1;
            while i < b.len() {
                if b[i] == '\\' {
                    out.push(b[i]);
                    if i + 1 < b.len() {
                        out.push(b[i + 1]);
                    }
                    i += 2;
                    continue;
                }
                out.push(b[i]);
                i += 1;
                if b[i - 1] == '"' {
                    break;
                }
            }
            continue;
        }

        // Comments -- only reachable outside a string, by construction.
        if b[i] == '/' && i + 1 < b.len() {
            if b[i + 1] == '/' {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            if b[i + 1] == '*' {
                // Rust block comments nest.
                let mut depth = 1usize;
                i += 2;
                while i < b.len() && depth > 0 {
                    if b[i] == '/' && i + 1 < b.len() && b[i + 1] == '*' {
                        depth += 1;
                        i += 2;
                    } else if b[i] == '*' && i + 1 < b.len() && b[i + 1] == '/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
        }

        out.push(b[i]);
        i += 1;
    }
    out
}

#[test]
fn hook_path_never_spawns_a_shell() {
    let code = code_only(HOOKS_SRC);
    // The exact primitive that made this exploitable: a shell interpreter,
    // which is what turns `; payload` in a user string into execution.
    for shell in ["\"sh\"", "\"bash\"", "\"zsh\"", "\"/bin/sh\"", "\"/bin/bash\""] {
        let spawn = format!("Command::new({})", shell);
        assert!(
            !code.contains(&spawn),
            "hooks.rs spawns a shell via {spawn}. The PreToolUse hook decides \
             whether a command may run; it must never itself run one. If a \
             preview feature is wanted, put it behind a command the user \
             invokes deliberately, not on the mandatory path of every Bash call."
        );
    }
}

#[test]
fn dry_run_preview_is_not_reintroduced() {
    let code = code_only(HOOKS_SRC);
    assert!(
        !code.contains("maybe_dry_run_intercept"),
        "the dry-run preview intercept is back in hooks.rs. It was removed \
         because substituting a verb cannot neutralise `; payload`, `&&`, \
         `$(..)` or a backtick in the rest of the command."
    );
}

#[test]
fn hook_path_does_not_substitute_verbs_in_user_commands() {
    let code = code_only(HOOKS_SRC);
    // The preview worked by rewriting the user's command and running it. Any
    // reappearance of that rewrite is the same bug wearing a new name.
    for pat in [
        r#".replace("kubectl apply""#,
        r#".replace("terraform apply""#,
        r#".replace("helm upgrade""#,
        r#".replace("pulumi up""#,
    ] {
        assert!(
            !code.contains(pat),
            "hooks.rs rewrites a user command ({pat}) -- the dry-run preview \
             pattern. Rewriting the verb leaves every metacharacter intact."
        );
    }
}

/// The comment explaining the removal is load-bearing documentation: it is the
/// only thing telling the next reader why previewing is not merely unimplemented.
#[test]
fn removal_rationale_is_documented() {
    assert!(
        HOOKS_SRC.contains("Dry-run interception: REMOVED"),
        "the comment recording why the dry-run preview was removed is gone. \
         Without it the next author reads an absent feature as a gap to fill."
    );
}

/// The scanner above is only worth having if it cannot be desynchronised: a
/// stripper that silently drops real code reports success on a file that
/// contains the defect. These are the vectors an auditor used to break the
/// first version, plus the shapes that must keep working.
#[test]
fn code_only_is_not_desynchronised() {
    // The exact input that defeated the original: a char literal holding a
    // double quote, then a string containing `/*`.
    let evil = r#"fn a() -> char { '"' }
fn b() { let _o = "/*"; let _ = std::process::Command::new("sh"); let _c = "*/"; }"#;
    let got = code_only(evil);
    assert!(
        got.contains("Command::new(\"sh\")"),
        "a char literal containing a quote desynchronised the stripper, hiding \
         a shell spawn from every assertion in this file. stripped:\n{got}"
    );

    // A spawn inside a raw string must stay visible -- dropping raw-string
    // contents would be a new blind spot in the same place.
    let raw = r###"fn c() { let s = r#"Command::new("sh")"#; let _ = s; }"###;
    assert!(
        code_only(raw).contains("Command::new(\"sh\")"),
        "raw-string contents were dropped, creating a blind spot"
    );

    // Comments must still be removed, or the explanatory block in hooks.rs
    // would trip the assertions it exists to explain.
    let commented = "// Command::new(\"sh\")\n/* Command::new(\"bash\") */\nlet x = 1;";
    let stripped = code_only(commented);
    assert!(
        !stripped.contains("Command::new"),
        "comments were not stripped: {stripped}"
    );
    assert!(stripped.contains("let x = 1;"), "real code was dropped: {stripped}");

    // Nested block comments: Rust allows them, and a naive scanner exits the
    // outer comment early and then reads the tail as code.
    let nested = "/* outer /* inner */ still comment */ let y = 2;";
    let n = code_only(nested);
    assert!(!n.contains("comment"), "nested block comment mishandled: {n}");
    assert!(n.contains("let y = 2;"), "code after a nested comment was lost: {n}");

    // A lifetime is not a char literal; mistaking it for one would consume the
    // following code.
    let lifetime = "fn f<'a>(s: &'a str) { let _ = std::process::Command::new(\"sh\"); }";
    assert!(
        code_only(lifetime).contains("Command::new(\"sh\")"),
        "a lifetime annotation was parsed as a char literal, hiding code"
    );

    // Non-vacuity: the stripper must not be returning everything unchanged.
    assert!(
        code_only("// gone\nkept").trim() == "kept",
        "stripper is a no-op, so every assertion in this file is vacuous"
    );
}

/// The stripper covers `hooks.rs`, but the dispatch path also calls into
/// `guard.rs`. A shell spawn added there would be out of the scanner's scope,
/// so it gets its own assertion rather than an assumption.
#[test]
fn guard_module_does_not_spawn_a_shell_either() {
    let src = include_str!("../src/commands/guard.rs");
    let code = code_only(src);
    for shell in ["\"sh\"", "\"bash\"", "\"zsh\"", "\"/bin/sh\"", "\"/bin/bash\""] {
        let spawn = format!("Command::new({})", shell);
        assert!(
            !code.contains(&spawn),
            "guard.rs spawns a shell via {spawn}. It is on the PreToolUse \
             dispatch path (load_enforced_policy_rules, maybe_sync_org_policy), \
             so a shell there is reachable from the same untrusted input."
        );
    }
}
