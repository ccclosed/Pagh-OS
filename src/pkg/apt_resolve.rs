//! Чистый резолвер зависимостей для `apt install <name>` (сторона планирования,

#![allow(dead_code)]

use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use super::apt_index::PackageIndex;

/// Errors from [`resolve_install`].
#[derive(Debug)]
pub enum AptError {
    /// The requested target is neither a real package nor a provided virtual
    NotFound(String),
}

/// Resolve the install plan for `target` against `index`, given the set of
pub fn resolve_install(
    index: &PackageIndex,
    target: &str,
    already_installed: &BTreeSet<String>,
) -> Result<Vec<String>, AptError> {
    // If the target is already installed, nothing to do.
    if already_installed.contains(target) {
        return Ok(Vec::new());
    }

    // The target must be satisfiable by the index (real or virtual).
    if index.get_provider(target).is_none() {
        return Err(AptError::NotFound(target.to_string()));
    }

    let mut order: Vec<String> = Vec::new();
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut on_stack: BTreeSet<String> = BTreeSet::new();

    visit(
        index,
        target,
        already_installed,
        &mut visited,
        &mut on_stack,
        &mut order,
    );

    Ok(order)
}

/// Post-order traversal that appends each real package to `order` after its
/// `pkg-N` depends on `pkg-(N-1)`) it recursed once per chain link and overflowed
fn visit(
    index: &PackageIndex,
    start: &str,
    already_installed: &BTreeSet<String>,
    visited: &mut BTreeSet<String>,
    on_stack: &mut BTreeSet<String>,
    order: &mut Vec<String>,
) {
    /// One node's traversal state — the heap-allocated equivalent of a single
    struct Frame {
        /// The resolved REAL package name this frame represents.
        real_name: String,
        /// The ordered chosen-dependency names to descend into, one per
        deps: Vec<String>,
        /// Index of the next entry in `deps` to descend into.
        idx: usize,
    }

    /// Attempt to "enter" `name`, mirroring the head of the original recursive
    fn enter(
        index: &PackageIndex,
        name: &str,
        already_installed: &BTreeSet<String>,
        visited: &BTreeSet<String>,
        on_stack: &mut BTreeSet<String>,
        stack: &mut Vec<Frame>,
    ) {
        // Resolve to the concrete providing record. If nothing provides `name`,
        let record = match index.get_provider(name) {
            Some(r) => r,
            None => return,
        };
        let real_name = record.package().to_string();

        // Skip anything already installed.
        if already_installed.contains(&real_name) {
            return;
        }
        // Already scheduled, or currently being expanded (cycle): do not re-expand.
        if visited.contains(&real_name) || on_stack.contains(&real_name) {
            return;
        }

        on_stack.insert(real_name.clone());

        // Compute the chosen dependency for each AND-group ONCE (not on every
        let mut deps: Vec<String> = Vec::new();
        for group in record.depends() {
            // Collect the group's OR-alternatives as owned names so the borrow of
            let alts: Vec<String> = group.alts().map(|a| a.to_string()).collect();
            // Pick the alternative to follow for this AND-group.
            if let Some(chosen) = choose_alternative(index, &alts, already_installed) {
                // If the chosen alternative is already installed, the group is
                if !already_installed.contains(&chosen) {
                    deps.push(chosen);
                }
            }
            // If no alternative is installed or in the index, skip the whole group
        }

        stack.push(Frame {
            real_name,
            deps,
            idx: 0,
        });
    }

    // Explicit heap-allocated worklist replacing the program call stack.
    let mut stack: Vec<Frame> = Vec::new();
    enter(
        index,
        start,
        already_installed,
        visited,
        on_stack,
        &mut stack,
    );

    loop {
        // Decide the next action against the top frame, releasing the borrow
        let next_dep: Option<String> = match stack.last_mut() {
            None => break,
            Some(frame) => {
                if frame.idx < frame.deps.len() {
                    let dep = frame.deps[frame.idx].clone();
                    frame.idx += 1;
                    Some(dep)
                } else {
                    None
                }
            }
        };

        match next_dep {
            // Descend into the next chosen dependency (process the child — and its
            Some(dep) => enter(
                index,
                &dep,
                already_installed,
                visited,
                on_stack,
                &mut stack,
            ),
            // All dependencies done: finish this node POST-ORDER — remove it from
            None => {
                let frame = stack.pop().expect("non-empty: last_mut returned Some");
                on_stack.remove(&frame.real_name);
                if visited.insert(frame.real_name.clone()) {
                    order.push(frame.real_name);
                }
            }
        }
    }
}

/// Choose which alternative of an OR-group to follow:
fn choose_alternative(
    index: &PackageIndex,
    alts: &[String],
    already_installed: &BTreeSet<String>,
) -> Option<String> {
    // Prefer an already-installed alternative.
    for alt in alts {
        if already_installed.contains(alt) {
            return Some(alt.clone());
        }
    }
    // Otherwise the first one present in the index.
    for alt in alts {
        if index.contains(alt) {
            return Some(alt.clone());
        }
    }
    None
}
