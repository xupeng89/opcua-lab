//! 配置加载基准：启动耗时几乎全花在「解析点位 JSON/TOML + 校验」上，
//! 点位规模从几百到上万都要能秒级启动。
//!
//! 跑：`cargo bench -p comm-config`。

use comm_config::{PointsConfig, cidr_hosts, validate_points};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::{hint::black_box, time::Duration};

/// 生成 `count` 个标量点位的 points.toml 文本（结构贴近实际设备导入）。
fn points_toml(count: usize) -> String {
    let mut text = String::from(
        r#"[[objects]]
id = "Process"
browse_name = "Process"
display_name = "Process"
"#,
    );
    for index in 0..count {
        text.push_str(&format!(
            r#"
[[points]]
id = "P{index:05}"
parent = "Process"
browse_name = "P{index:05}"
display_name = "Point {index}"
description = "bench point"
engineering_unit = "bar"
data_type = "double"
initial_value = 1.0
access = "read_write"
"#
        ));
    }
    text
}

fn bench_points_parse(c: &mut Criterion) {
    let mut group = c.benchmark_group("config_points");
    group.measurement_time(Duration::from_secs(5));
    for count in [500usize, 5_000, 20_000] {
        let text = points_toml(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::new("parse", count), &text, |b, text| {
            b.iter(|| {
                let config: PointsConfig = toml::from_str(black_box(text)).expect("解析失败");
                black_box(config);
            });
        });
    }
    group.finish();
}

fn bench_points_parse_and_validate(c: &mut Criterion) {
    let mut group = c.benchmark_group("config_points");
    group.measurement_time(Duration::from_secs(5));
    for count in [500usize, 5_000, 20_000] {
        let text = points_toml(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(
            BenchmarkId::new("parse_and_validate", count),
            &text,
            |b, text| {
                b.iter(|| {
                    let config: PointsConfig = toml::from_str(black_box(text)).expect("解析失败");
                    validate_points(&config).expect("校验失败");
                    black_box(config);
                });
            },
        );
    }
    group.finish();
}

fn bench_cidr_expand(c: &mut Criterion) {
    let mut group = c.benchmark_group("config_cidr");
    for cidr in ["192.168.1.0/24", "10.0.0.0/20"] {
        group.bench_with_input(BenchmarkId::new("expand", cidr), cidr, |b, cidr| {
            b.iter(|| black_box(cidr_hosts(black_box(cidr)).expect("展开失败")));
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_points_parse,
    bench_points_parse_and_validate,
    bench_cidr_expand
);
criterion_main!(benches);
