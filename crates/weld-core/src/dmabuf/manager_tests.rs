use std::{cell::Cell, rc::Rc};

use ash::vk::Handle;
use weld_client::{
    ClientBufferId, ClientBufferLease, ClientBufferMetadata, ClientBufferUseId, ClientSourceId,
    Extent,
};

use super::{AcquiredSources, ImportId, PendingGpuLeases, SupersededImports};

fn counted_lease(completed: Rc<Cell<usize>>, use_local: u64) -> ClientBufferLease {
    let source = ClientSourceId::new(1);
    ClientBufferLease::new(
        ClientBufferId::new(source, 1),
        ClientBufferUseId::new(source, use_local),
        ClientBufferMetadata::new(Extent::new(1, 1), false),
        Rc::new(()),
        move |_| completed.set(completed.get() + 1),
    )
    .expect("matching source")
}

#[test]
fn superseded_use_releases_before_its_snapshot_identity_is_retired() {
    let completed = Rc::new(Cell::new(0));
    let mut superseded = SupersededImports::default();
    let id = ImportId::new(1);

    superseded.release(id, counted_lease(completed.clone(), 1));

    assert_eq!(completed.get(), 1);
    assert!(superseded.0.contains(&id));
    superseded.0.clear();
    assert_eq!(completed.get(), 1);
}

#[test]
fn superseding_repeated_imports_releases_each_use_and_retains_one_identity() {
    let completed = Rc::new(Cell::new(0));
    let mut superseded = SupersededImports::default();
    for use_local in 1..=4 {
        superseded.release(
            ImportId::new(1),
            counted_lease(completed.clone(), use_local),
        );
    }
    assert_eq!(completed.get(), 4);
    assert_eq!(superseded.0.len(), 1);
}

#[test]
fn superseding_preserves_other_consumers_and_gpu_pending_uses() {
    let completed = Rc::new(Cell::new(0));
    let lease = counted_lease(completed.clone(), 1);
    let exporter = lease.clone();
    let mut pending = PendingGpuLeases::default();
    let sampled = counted_lease(completed.clone(), 2);
    let sampled_id = sampled.use_id();
    pending.retain(sampled_id, sampled);

    SupersededImports::default().release(ImportId::new(1), lease);
    assert_eq!(completed.get(), 0);
    drop(exporter);
    assert_eq!(completed.get(), 1);
    pending.complete(sampled_id);
    assert_eq!(completed.get(), 2);
}

fn image(raw: u64) -> ash::vk::Image {
    ash::vk::Image::from_raw(raw)
}

#[test]
fn shared_source_stays_acquired_until_its_final_use_retires() {
    let source = image(1);
    let mut acquired = AcquiredSources::default();
    acquired.retain(source);
    acquired.retain(source);

    let first_retirement = acquired.plan_retirements([source]).unwrap();
    assert!(first_retirement.releases.is_empty());
    acquired.commit_retirements(&first_retirement);
    assert!(acquired.contains(source));

    let final_retirement = acquired.plan_retirements([source]).unwrap();
    assert_eq!(final_retirement.releases, [source]);
    acquired.commit_retirements(&final_retirement);
    assert!(!acquired.contains(source));
}

#[test]
fn one_retirement_batch_releases_a_shared_source_once() {
    let source = image(1);
    let mut acquired = AcquiredSources::default();
    acquired.retain(source);
    acquired.retain(source);

    let retirement = acquired.plan_retirements([source, source]).unwrap();
    assert_eq!(retirement.releases, [source]);
    acquired.commit_retirements(&retirement);
    assert!(!acquired.contains(source));
}

#[test]
fn retirement_underflow_is_rejected_without_mutating_the_ledger() {
    let source = image(1);
    let mut acquired = AcquiredSources::default();
    acquired.retain(source);

    assert!(acquired.plan_retirements([source, source]).is_err());
    assert!(acquired.contains(source));
}

#[test]
fn gpu_completion_drops_only_the_manager_consumer_of_a_shared_lease() {
    let completed = Rc::new(Cell::new(0));
    let completed_for_callback = completed.clone();
    let source = ClientSourceId::new(1);
    let lease = ClientBufferLease::new(
        ClientBufferId::new(source, 1),
        ClientBufferUseId::new(source, 1),
        ClientBufferMetadata::new(Extent::new(1, 1), false),
        Rc::new(()),
        move |_| completed_for_callback.set(completed_for_callback.get() + 1),
    )
    .expect("matching source");
    let exporter = lease.clone();
    let mut pending = PendingGpuLeases::default();
    let use_id = lease.use_id();
    pending.retain(use_id, lease);

    pending.complete(use_id);
    assert_eq!(completed.get(), 0);

    drop(exporter);
    assert_eq!(completed.get(), 1);
}

#[test]
fn gpu_completion_ids_keep_adapter_namespaces_distinct() {
    let completed = Rc::new(Cell::new(0));
    let mut pending = PendingGpuLeases::default();
    for source in [ClientSourceId::new(1), ClientSourceId::new(2)] {
        let completed = completed.clone();
        let use_id = ClientBufferUseId::new(source, 1);
        let lease = ClientBufferLease::new(
            ClientBufferId::new(source, 1),
            use_id,
            ClientBufferMetadata::new(Extent::new(1, 1), false),
            Rc::new(()),
            move |_| completed.set(completed.get() + 1),
        )
        .expect("matching source");
        pending.retain(use_id, lease);
    }

    pending.complete(ClientBufferUseId::new(ClientSourceId::new(1), 1));
    assert_eq!(completed.get(), 1);
    pending.complete(ClientBufferUseId::new(ClientSourceId::new(2), 1));
    assert_eq!(completed.get(), 2);
}
