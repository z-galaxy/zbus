use std::collections::{HashMap, HashSet};

pub(super) fn short_name(interface: &str) -> &str {
    interface.rsplit('.').next().unwrap()
}

/// Keep the first occurrence of each name and number duplicates in input order.
pub(super) fn allocate(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut names: Vec<_> = names.collect();
    // A suffix must not take a name that appears later in the input.
    let mut taken: HashSet<_> = names.iter().cloned().collect();
    let mut suffixes = HashMap::new();
    for name in &mut names {
        let suffix = suffixes.entry(name.clone()).or_insert(0);
        *suffix += 1;
        if *suffix == 1 {
            continue;
        }
        loop {
            let candidate = format!("{name}{suffix}");
            if taken.insert(candidate.clone()) {
                *name = candidate;
                break;
            }
            *suffix += 1;
        }
    }

    names
}
