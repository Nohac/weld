//! Adapter-owned buffer access with explicit per-commit completion.

use std::{any::Any, fmt, rc::Rc};

use crate::{ClientSourceId, Extent};

/// Stable identity for one reusable allocation owned by a client adapter.
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ClientBufferId {
    source: ClientSourceId,
    local: u64,
}

impl ClientBufferId {
    pub const fn new(source: ClientSourceId, local: u64) -> Self {
        Self { source, local }
    }

    pub const fn source(self) -> ClientSourceId {
        self.source
    }

    pub const fn local(self) -> u64 {
        self.local
    }
}

/// Stable identity for one committed use and its independent release duty.
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ClientBufferUseId {
    source: ClientSourceId,
    local: u64,
}

impl ClientBufferUseId {
    pub const fn new(source: ClientSourceId, local: u64) -> Self {
        Self { source, local }
    }

    pub const fn source(self) -> ClientSourceId {
        self.source
    }

    pub const fn local(self) -> u64 {
        self.local
    }
}

#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientBufferLeaseSourceMismatch {
    pub buffer: ClientBufferId,
    pub use_id: ClientBufferUseId,
}

impl fmt::Display for ClientBufferLeaseSourceMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "buffer source {} does not match committed-use source {}",
            self.buffer.source().raw(),
            self.use_id.source().raw()
        )
    }
}

impl std::error::Error for ClientBufferLeaseSourceMismatch {}

/// Adapter-independent metadata needed before resolving native buffer access.
#[cfg_attr(feature = "serde", derive(serde::Deserialize, serde::Serialize))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientBufferMetadata {
    pub extent: Extent,
    pub opaque: bool,
}

impl ClientBufferMetadata {
    pub const fn new(extent: Extent, opaque: bool) -> Self {
        Self { extent, opaque }
    }
}

struct Completion {
    use_id: ClientBufferUseId,
    notify: Option<Box<dyn FnOnce(ClientBufferUseId)>>,
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(notify) = self.notify.take() {
            notify(self.use_id);
        }
    }
}

/// One retained consumer reference to a committed client-buffer use.
///
/// The adapter-private access payload and completion token are intentionally
/// `Rc` backed. A lease therefore cannot cross threads or enter ECS. Clone a
/// lease for each local consumer; the source is notified exactly once after
/// the final clone is dropped.
#[derive(Clone)]
pub struct ClientBufferLease {
    buffer: ClientBufferId,
    metadata: ClientBufferMetadata,
    access: Rc<dyn Any>,
    completion: Rc<Completion>,
}

impl ClientBufferLease {
    pub fn new<T>(
        buffer: ClientBufferId,
        use_id: ClientBufferUseId,
        metadata: ClientBufferMetadata,
        access: Rc<T>,
        notify: impl FnOnce(ClientBufferUseId) + 'static,
    ) -> Result<Self, ClientBufferLeaseSourceMismatch>
    where
        T: Any,
    {
        if buffer.source() != use_id.source() {
            return Err(ClientBufferLeaseSourceMismatch { buffer, use_id });
        }
        Ok(Self {
            buffer,
            metadata,
            access,
            completion: Rc::new(Completion {
                use_id,
                notify: Some(Box::new(notify)),
            }),
        })
    }

    pub const fn buffer(&self) -> ClientBufferId {
        self.buffer
    }

    pub fn use_id(&self) -> ClientBufferUseId {
        self.completion.use_id
    }

    pub const fn metadata(&self) -> ClientBufferMetadata {
        self.metadata
    }

    /// Resolves the payload only in the importer registered by its source.
    pub fn access<T: Any>(&self) -> Option<&T> {
        self.access.downcast_ref()
    }

    /// Clones the adapter-private access payload without changing completion ownership.
    ///
    /// Importers use this to retain native access independently from the
    /// committed-use lease. The returned payload does not keep the use alive;
    /// consumers that outlive the import call must also retain a lease clone.
    pub fn access_rc<T: Any>(&self) -> Option<Rc<T>> {
        self.access.clone().downcast().ok()
    }

    pub fn same_use(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.completion, &other.completion)
    }

    /// Relays this committed use into another adapter namespace.
    ///
    /// The destination reuses the erased native-access payload, while its
    /// completion owns this upstream lease. Completing the destination use
    /// therefore releases exactly one upstream consumer.
    pub fn relay(
        self,
        buffer: ClientBufferId,
        use_id: ClientBufferUseId,
    ) -> Result<Self, ClientBufferLeaseSourceMismatch> {
        if buffer.source() != use_id.source() {
            return Err(ClientBufferLeaseSourceMismatch { buffer, use_id });
        }
        let metadata = self.metadata;
        let access = self.access.clone();
        Ok(Self {
            buffer,
            metadata,
            access,
            completion: Rc::new(Completion {
                use_id,
                notify: Some(Box::new(move |_| drop(self))),
            }),
        })
    }
}

impl fmt::Debug for ClientBufferLease {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientBufferLease")
            .field("buffer", &self.buffer)
            .field("use_id", &self.use_id())
            .field("metadata", &self.metadata)
            .finish_non_exhaustive()
    }
}
