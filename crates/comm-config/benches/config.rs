//! 应用配置基准：CIDR 展开（局域网探测配置校验用）。
//!
//! 跑：`cargo bench -p comm-config`；点位解析/校验基准在 `comm-points`。

use comm_config::cidr_hosts;
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use std::hint::black_box;

fn bench_cidr_expand(c: &mut Criterion) {
    let mut group = c.benchmark_group("config_cidr");
    for cidr in ["192.168.1.0/24", "10.0.0.0/20"] {
        group.bench_with_input(BenchmarkId::new("expand", cidr), cidr, |b, cidr| {
            b.iter(|| black_box(cidr_hosts(black_box(cidr)).expect("展开失败")));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_cidr_expand);
criterion_main!(benches);
