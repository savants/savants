# dead-code-question — negative control

Measured 2026-10-27: a **no-plugin baseline arm answered this correctly and
completely**, using `cargo build`'s own output:

    warning: function `drain_queue` is never used

The fixture is Rust, and rustc ships a cross-module dead-code lint. The
baseline also noticed the three tests would need deleting with it, and raised
that `Queue` would become push-only.

So this case does not demonstrate the code graph. It is kept deliberately, as
a control: a green here proves the harness runs and the skill does not make
answers *worse*, nothing more. Tagged `baseline-also-passes` so its score is
never quoted as product value.

`reflective-dispatch-question` is the case that separates the arms — Python
dynamic dispatch, where there is no compiler to fall back on and both grep
and a call-graph index come back empty.
