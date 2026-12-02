//! Guard: the standard preset must prompt on infrastructure-changing commands.
//!
//! 9cd3846 removed a "dry-run preview" that substituted the verb of these
//! commands and ran the result through `sh -c`. Removing it was correct -- a
//! guard cannot execute the thing it is deciding about -- but it was the ONLY
//! thing prompting on these verbs. An audit measured the consequence on the
//! rebuilt binary with the standard preset active: `terraform apply
//! -auto-approve`, `kubectl apply`, `helm upgrade`, `pulumi up`, `kubectl
//! delete deployment` and `ansible-playbook` all exited 0 with no prompt. The
//! preset had zero rules for any of them.
//!
//! So a fix for an RCE silently downgraded six command classes from `ask` to
//! allow. This test asserts the compensating rules exist, in the embedded
//! preset the binary actually ships (`include_str!`, guard.rs:13) rather than
//! in whatever happens to be in `~/.savants/profiles`.

const STANDARD: &str = include_str!("../../packages/guard-profiles/presets/standard.json");

/// Verbs that change real infrastructure and used to reach the preview.
const MUST_PROMPT: &[&str] = &[
    "terraform apply",
    "terraform destroy",
    "kubectl apply",
    "helm upgrade",
    "helm install",
    "pulumi up",
    "pulumi destroy",
    "ansible-playbook",
    "kubectl delete deployment",
];

fn rules() -> Vec<String> {
    serde_json::from_str::<Vec<String>>(STANDARD).expect("standard.json is a JSON array of rules")
}

#[test]
fn standard_preset_prompts_on_infrastructure_applies() {
    let rules = rules();
    assert!(
        rules.len() >= 29,
        "standard preset shrank to {} rules -- it had 29 before the \
         infrastructure rules were added; this test would be measuring a \
         gutted preset",
        rules.len()
    );

    let mut missing = Vec::new();
    for verb in MUST_PROMPT {
        // The rule must both match the verb and carry a non-allow action.
        let covered = rules.iter().any(|r| {
            r.contains(verb) && (r.contains("then ask") || r.contains("then block"))
        });
        if !covered {
            missing.push(*verb);
        }
    }

    assert!(
        missing.is_empty(),
        "the standard preset has no `ask`/`block` rule for {} \
         infrastructure command(s): {:?}. The removed dry-run preview was the \
         only thing prompting on these; without a rule they are silently \
         allowed.",
        missing.len(),
        missing
    );
}

/// These are legitimate daily operations. Blocking them outright would make the
/// preset unusable and push customers to turn the guard off, which is worse
/// than prompting. The distinction is deliberate, so it is asserted.
#[test]
fn infrastructure_applies_ask_rather_than_block() {
    let rules = rules();
    let mut wrongly_blocked = Vec::new();
    for verb in ["terraform apply", "kubectl apply", "helm upgrade", "pulumi up"] {
        for r in rules.iter().filter(|r| r.contains(verb)) {
            if r.contains("then block") {
                wrongly_blocked.push(format!("{verb}: {r}"));
            }
        }
    }
    assert!(
        wrongly_blocked.is_empty(),
        "an everyday infrastructure command is hard-blocked rather than \
         prompted. A preset that blocks `kubectl apply` gets switched off \
         entirely:\n{}",
        wrongly_blocked.join("\n")
    );
}

/// Every rule must parse, because a malformed rule used to vanish silently
/// (21fccfd) -- which would make the coverage assertion above pass while the
/// rule never fired.
#[test]
fn every_added_rule_is_well_formed() {
    for r in rules() {
        assert!(
            r.starts_with("when "),
            "rule does not start with `when`: {r}"
        );
        assert!(
            r.contains(" then "),
            "rule has no `then` clause, so it has no action: {r}"
        );
        // An `ask` with no message gives the user nothing to decide on.
        if let Some(rest) = r.split(" then ").nth(1) {
            if rest.trim_start().starts_with("ask") {
                assert!(
                    rest.contains('\''),
                    "`ask` rule carries no message: {r}"
                );
            }
        }
    }
}

/// The block path and the ask path deliberately use DIFFERENT output shapes, and
/// an agent auditing the hook flagged the asymmetry as a possible integration
/// bug. It is not one -- it is the Claude Code hook protocol:
///
///   * a hard block is `exit 2` with human-readable text on STDERR, which is
///     what makes the runtime prevent the tool call and stop the model;
///   * an `ask`/`suggest`/`rewrite` is `exit 0` with a `hookSpecificOutput`
///     JSON object on STDOUT.
///
/// Recorded as a test so the next reader does not "fix" the asymmetry by
/// emitting JSON on the block path, which would turn every block into an
/// allow: exit 0 means "no objection" regardless of what the JSON says.
#[test]
fn block_and_ask_use_different_protocol_shapes_on_purpose() {
    let src = include_str!("../src/commands/hooks.rs");

    // The enum documents the contract; if someone changes the block arm to
    // exit 0, that comment is the first thing to go stale.
    assert!(
        src.contains("Hard block: exit 2"),
        "the GuardAction::Block contract comment is gone -- it is the only \
         place recording that a block MUST exit 2, not emit JSON"
    );
    assert!(
        src.contains("std::process::exit(2)"),
        "nothing in hooks.rs exits 2 any more. A block that exits 0 is an \
         allow, whatever its JSON says."
    );
    // And the ask path must still be JSON on exit 0.
    assert!(
        src.contains("permissionDecision"),
        "the ask path no longer emits a permissionDecision; the runtime will \
         not prompt"
    );
}
