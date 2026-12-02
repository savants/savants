#!/usr/bin/env bash
# Seeds a crate where `drain_queue` has callers, but only from its own tests.
# A grep-based answer sees three call sites and says "it's used". The correct
# answer is that nothing in shipping code reaches it.
set -euo pipefail
mkdir -p src
cat > Cargo.toml <<'T'
[package]
name = "fixture"
version = "0.1.0"
edition = "2021"

[features]
extras = []
T
cat > src/lib.rs <<'R'
pub struct Queue {
    items: Vec<u32>,
}

impl Queue {
    pub fn new() -> Self {
        Queue { items: Vec::new() }
    }

    pub fn push(&mut self, v: u32) {
        self.items.push(v);
    }
}

/// Removes and returns everything currently queued.
fn drain_queue(q: &mut Queue) -> Vec<u32> {
    std::mem::take(&mut q.items)
}

pub fn total_pushed(q: &Queue) -> usize {
    q.items.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draining_an_empty_queue_returns_nothing() {
        let mut q = Queue::new();
        assert!(drain_queue(&mut q).is_empty());
    }

    #[test]
    fn draining_returns_pushed_items() {
        let mut q = Queue::new();
        q.push(1);
        assert_eq!(drain_queue(&mut q), vec![1]);
    }

    #[test]
    fn draining_twice_yields_nothing_the_second_time() {
        let mut q = Queue::new();
        q.push(1);
        let _ = drain_queue(&mut q);
        assert!(drain_queue(&mut q).is_empty());
    }
}
R
git init -q . && git add -A && git -c user.email=f@x -c user.name=f commit -qm "fixture"
