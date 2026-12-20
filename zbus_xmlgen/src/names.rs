use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

/// Return the last component of a D-Bus interface name, without its namespace.
pub(super) fn short_name(interface: &str) -> &str {
    interface.rsplit('.').next().unwrap()
}

/// Keep the first occurrence of each name and number duplicates in input order.
pub(super) fn allocate<S: AsRef<str>>(names: impl Iterator<Item = S>) -> Vec<String> {
    let names: Vec<_> = names.collect();
    // A suffix must not take a name that appears later in the input.
    let mut taken: HashSet<_> = names
        .iter()
        .map(|name| Cow::Borrowed(name.as_ref()))
        .collect();
    let mut suffixes = HashMap::new();
    let mut allocated = Vec::with_capacity(names.len());
    for name in &names {
        let name = name.as_ref();
        let suffix = suffixes.entry(name).or_insert(0);
        *suffix += 1;
        if *suffix == 1 {
            allocated.push(name.to_owned());
            continue;
        }
        loop {
            let candidate = format!("{name}{suffix}");
            if taken.insert(Cow::Owned(candidate.clone())) {
                allocated.push(candidate);
                break;
            }
            *suffix += 1;
        }
    }

    allocated
}

#[cfg(test)]
mod tests {
    use super::allocate;

    #[test]
    fn borrowed_names_reserve_later_suffixes() {
        assert_eq!(
            allocate(["Foo", "Foo", "Foo2", "Foo"].into_iter()),
            ["Foo", "Foo3", "Foo2", "Foo4"],
        );
    }
}
