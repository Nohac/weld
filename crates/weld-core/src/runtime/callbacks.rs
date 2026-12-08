//! Shared ordered frame-callback retirement. Native completion and virtual
//! callback opportunities feed this ledger independently of GPU buffer release.
use crate::{OutputId, server::ServerState};
use std::collections::{HashSet, VecDeque};

#[derive(Debug)]
struct CallbackBatch {
    id: u64,
    pending_outputs: HashSet<OutputId>,
}

#[derive(Default, Debug)]
pub(crate) struct CallbackLedger {
    batches: VecDeque<CallbackBatch>,
}

impl CallbackLedger {
    pub(crate) fn push(
        &mut self,
        id: u64,
        outputs: impl IntoIterator<Item = OutputId>,
    ) -> Vec<u64> {
        let pending_outputs = outputs.into_iter().collect::<HashSet<_>>();
        self.batches.push_back(CallbackBatch {
            id,
            pending_outputs,
        });
        self.take_completed_prefix()
    }

    pub(crate) fn retire(&mut self, id: u64, output: OutputId) -> Vec<u64> {
        if let Some(batch) = self.batches.iter_mut().find(|batch| batch.id == id) {
            batch.pending_outputs.remove(&output);
        }
        self.take_completed_prefix()
    }

    pub(crate) fn remove_output(&mut self, output: OutputId) -> Vec<u64> {
        self.retire_outputs([output])
    }

    /// Transfer callback progress away from unavailable local attachments. This
    /// does not retire native frame admissions or any GPU buffer-use lease.
    pub(crate) fn retire_outputs(
        &mut self,
        outputs: impl IntoIterator<Item = OutputId>,
    ) -> Vec<u64> {
        for output in outputs {
            for batch in &mut self.batches {
                batch.pending_outputs.remove(&output);
            }
        }
        self.take_completed_prefix()
    }

    /// A nested presentation can supersede compositions that were never
    /// presented. Completing the newest retires its older batches on that output.
    pub(crate) fn retire_through(&mut self, id: u64, output: OutputId) -> Vec<u64> {
        for batch in &mut self.batches {
            if batch.id <= id {
                batch.pending_outputs.remove(&output);
            }
        }
        self.take_completed_prefix()
    }

    fn take_completed_prefix(&mut self) -> Vec<u64> {
        let mut completed = Vec::new();
        while self
            .batches
            .front()
            .is_some_and(|batch| batch.pending_outputs.is_empty())
        {
            if let Some(batch) = self.batches.pop_front() {
                completed.push(batch.id);
            }
        }
        completed
    }
}

pub(crate) fn complete_callback_batches(
    server: &mut ServerState,
    batches: impl IntoIterator<Item = u64>,
) {
    for id in batches {
        server.complete_frame_callbacks(id);
    }
}

pub(crate) fn stage_callback_batch(
    ledger: &mut CallbackLedger,
    server: &mut ServerState,
    outputs: impl IntoIterator<Item = OutputId>,
) -> Option<u64> {
    if !server.presentation_requested() {
        return None;
    }
    Some(stage_composition_callbacks(ledger, server, outputs))
}

/// Nested composition stages even with no new callbacks: its eventual present
/// retires earlier superseded compositions, including after an acquire timeout.
pub(crate) fn stage_composition_callbacks(
    ledger: &mut CallbackLedger,
    server: &mut ServerState,
    outputs: impl IntoIterator<Item = OutputId>,
) -> u64 {
    let id = server.stage_frame_callbacks();
    let completed = ledger.push(id, outputs);
    complete_callback_batches(server, completed);
    id
}
