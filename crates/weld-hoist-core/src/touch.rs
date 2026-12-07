//! Bounded touch validation and teardown at both relay boundaries.
use std::collections::HashMap;
use weld_client::{ClientInputTarget, ClientSurfaceId, MAX_TOUCH_CONTACTS, TouchEvent, TouchId};

#[derive(Default)]
pub(super) struct TouchLedger {
    contacts: HashMap<TouchId, ClientInputTarget>,
    pending: Vec<ClientInputTarget>,
}

impl TouchLedger {
    pub fn accepts(&self, target: ClientInputTarget, event: TouchEvent) -> bool {
        if !matches!(target, ClientInputTarget::Touch { .. }) || !event.is_valid() {
            return false;
        }
        match event {
            TouchEvent::Down { id, .. } => {
                !self.contacts.contains_key(&id)
                    && self.contacts.len() < MAX_TOUCH_CONTACTS
                    && (self.pending.contains(&target) || self.pending.len() < MAX_TOUCH_CONTACTS)
            }
            TouchEvent::Motion { id, .. } | TouchEvent::Up { id } => {
                self.contacts.get(&id) == Some(&target)
            }
            TouchEvent::Frame => self.pending.contains(&target),
            TouchEvent::Cancel => {
                self.pending.contains(&target)
                    || self.contacts.values().any(|current| *current == target)
            }
        }
    }
    pub fn observe(&mut self, target: ClientInputTarget, event: TouchEvent) -> bool {
        if !self.accepts(target, event) {
            return false;
        }
        match event {
            TouchEvent::Down { id, .. } => {
                self.contacts.insert(id, target);
            }
            TouchEvent::Up { id } => {
                self.contacts.remove(&id);
            }
            TouchEvent::Cancel => {
                self.contacts.retain(|_, current| *current != target);
            }
            _ => {}
        }
        if matches!(event, TouchEvent::Frame | TouchEvent::Cancel) {
            self.pending.retain(|current| *current != target);
        } else if !self.pending.contains(&target) {
            self.pending.push(target);
        }
        true
    }
    pub fn retire(&mut self, matches: impl Fn(ClientSurfaceId) -> bool) -> Vec<ClientInputTarget> {
        let mut targets = Vec::new();
        for target in self
            .contacts
            .values()
            .copied()
            .chain(self.pending.iter().copied())
        {
            if matches(target.surface()) && !targets.contains(&target) {
                targets.push(target);
            }
        }
        self.contacts.retain(|_, target| !targets.contains(target));
        self.pending.retain(|target| !targets.contains(target));
        targets
    }
}
