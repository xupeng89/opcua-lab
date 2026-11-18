//! PointStore 吞吐基准：采集侧高频写入是热路径，这里给出可回归的数字。
//!
//! 跑：`cargo bench -p comm-core`（单独跑某组：`cargo bench -p comm-core -- update`）。
//! 结论口径：`update` 是写锁 + 事件广播，`snapshot` 是全表克隆，
//! 两者都随点位数线性变化；有订阅者时多一次 broadcast 分发。

use comm_core::{PointStore, PointValue};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

/// 预置 `count` 个 Double 点位（`P0000..`）。
fn store_with(count: usize) -> PointStore {
    let store = PointStore::new(64);
    for index in 0..count {
        store
            .register(format!("P{index:04}"), PointValue::Double(index as f64))
            .expect("预置点位失败");
    }
    store
}

fn bench_update(c: &mut Criterion) {
    let mut group = c.benchmark_group("store_update");
    for count in [1_000usize, 10_000, 100_000] {
        let store = store_with(count);
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(BenchmarkId::new("hot_point", count), &count, |b, _| {
            let mut tick = 0.0;
            b.iter(|| {
                tick += 1.0;
                store
                    .update("P0000", PointValue::Double(black_box(tick)))
                    .expect("更新失败");
            });
        });
    }
    group.finish();
}

fn bench_update_random(c: &mut Criterion) {
    let mut group = c.benchmark_group("store_update_random");
    for count in [1_000usize, 10_000] {
        let store = store_with(count);
        // 预生成点位下标，避免把格式化开销算进写入路径。
        let ids: Vec<String> = (0..count).map(|index| format!("P{index:04}")).collect();
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(BenchmarkId::new("rotating", count), &count, |b, _| {
            let mut cursor = 0usize;
            b.iter(|| {
                cursor = (cursor + 1) % ids.len();
                store
                    .update(&ids[cursor], PointValue::Double(black_box(cursor as f64)))
                    .expect("更新失败");
            });
        });
    }
    group.finish();
}

fn bench_snapshot(c: &mut Criterion) {
    let mut group = c.benchmark_group("store_snapshot");
    for count in [1_000usize, 10_000, 100_000] {
        let store = store_with(count);
        group.throughput(Throughput::Elements(count as u64));
        group.bench_with_input(BenchmarkId::new("all_points", count), &count, |b, _| {
            b.iter(|| black_box(store.snapshot().expect("快照失败")));
        });
    }
    group.finish();
}

fn bench_update_with_subscriber(c: &mut Criterion) {
    let mut group = c.benchmark_group("store_update_with_subscriber");
    for count in [1_000usize, 10_000] {
        let store = store_with(count);
        // 订阅者保持存活但不消费，事件会堆在 broadcast 环形缓冲里。
        let receiver = store.subscribe();
        group.throughput(Throughput::Elements(1));
        group.bench_with_input(BenchmarkId::new("hot_point", count), &count, |b, _| {
            let mut tick = 0.0;
            b.iter(|| {
                tick += 1.0;
                store
                    .update("P0000", PointValue::Double(black_box(tick)))
                    .expect("更新失败");
            });
        });
        drop(receiver);
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_update,
    bench_update_random,
    bench_snapshot,
    bench_update_with_subscriber
);
criterion_main!(benches);
