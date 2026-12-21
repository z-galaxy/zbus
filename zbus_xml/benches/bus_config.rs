//! What a bus configuration file costs to parse, from its text in memory to the `BusConfig` that
//! it gives, on files typical of a system (`tests/data/bus_config/typical`):
//!
//! - `parse_bus_config/system.conf`: the configuration of the system bus: what the bus listens on,
//!   where its services are, and its default policy.
//! - `parse_bus_config/Tasks1.conf`: the policy of a service as large as the largest of a system,
//!   the largest of the files: 438 lines, with 105 rules.

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};

use zbus_xml::bus_config::BusConfig;

fn parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse_bus_config");
    for (id, text) in FILES {
        group.bench_function(id, |b| {
            b.iter(|| BusConfig::try_from(black_box(text)).unwrap())
        });
    }
    group.finish();
}

/// The files that the benchmarks parse, by their ids.
const FILES: [(&str, &str); 2] = [
    (
        "system.conf",
        include_str!("../tests/data/bus_config/typical/system.conf"),
    ),
    (
        "Tasks1.conf",
        include_str!("../tests/data/bus_config/typical/system.d/org.example.Tasks1.conf"),
    ),
];

criterion_group!(benches, parse);
criterion_main!(benches);
