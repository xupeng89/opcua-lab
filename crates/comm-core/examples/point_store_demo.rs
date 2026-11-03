use comm_core::{PointStore, PointValue};
use std::time::Duration;
use tokio::sync::broadcast;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = PointStore::new(1024);

    store.register("Temperature", PointValue::Double(25.0))?;
    store.register("Pressure", PointValue::Double(1.2))?;

    println!("已注册 {} 个点位", store.snapshot()?.len());

    let mut receiver = store.subscribe();

    let producer_store = store.clone();

    let producer = tokio::spawn(async move {
        for index in 1..=5 {
            tokio::time::sleep(Duration::from_secs(1)).await;

            let value = 25.0 + index as f64 * 0.5;

            producer_store
                .update("Temperature", PointValue::Double(value))
                .expect("更新 Temperature 失败");
        }
    });

    let consumer = tokio::spawn(async move {
        let mut received = 0;

        while received < 5 {
            match receiver.recv().await {
                Ok(comm_core::RuntimeEvent::PointChanged(event)) => {
                    println!(
                        "[{}] {:?} | revision={}",
                        event.id, event.state.value, event.state.revision
                    );
                    received += 1;
                }
                Ok(comm_core::RuntimeEvent::Shutdown) => {
                    break;
                }
                Err(broadcast::error::RecvError::Lagged(count)) => {
                    eprintln!("丢失 {count} 条事件");
                    break;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    producer.await?;
    consumer.await?;

    println!("最终状态:");
    for state in store.snapshot()? {
        println!(
            "{} = {:?}, revision={}",
            state.id, state.value, state.revision
        );
    }

    Ok(())
}
