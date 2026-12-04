use std::{fs, process, time::Duration};
use weld_accessibility::{Query, inspect};

#[test]
#[ignore = "requires a desktop AT-SPI registry"]
fn repeated_inspections_release_descriptors() -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let inspect_self = || async {
            let snapshot = inspect(process::id(), Query::default(), || Ok(())).await?;
            anyhow::ensure!(
                snapshot.reason.as_deref()
                    == Some("application has no registered accessible window"),
                "inspection did not reach the registry: {snapshot:?}"
            );
            Ok::<_, anyhow::Error>(())
        };
        inspect_self().await?;
        let open = || Ok::<_, std::io::Error>(fs::read_dir("/proc/self/fd")?.count());
        let baseline = open()?;
        for _ in 0..8 {
            inspect_self().await?;
        }
        for _ in 0..50 {
            if open()? <= baseline {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        anyhow::bail!("descriptor count grew from {baseline} to {}", open()?)
    })
}
