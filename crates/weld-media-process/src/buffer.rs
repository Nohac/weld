//! The worker holds an open descriptor per slot, pinning each object's inode.
//! Reusing a slot replaces its descriptor and layout atomically on the RPC lane.

use anyhow::{Context, Result, ensure};
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, fstat, memfd_create};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    os::fd::OwnedFd,
};
use weld_media_vaapi::{VaapiDmabuf, VaapiDmabufObject, VaapiDmabufPlane, VaapiEncodeInput};

const SLOTS: usize = 16;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Layout {
    width: u32,
    height: u32,
    fourcc: u32,
    objects: Vec<(u32, u64)>,
    planes: Vec<(u8, u32, u32)>,
}

impl Layout {
    pub(crate) fn export(buffer: VaapiDmabuf) -> (Self, Vec<OwnedFd>) {
        let (objects, descriptors) = buffer
            .objects
            .into_iter()
            .map(|object| ((object.size, object.modifier), object.file_descriptor))
            .unzip();
        let planes = buffer
            .planes
            .into_iter()
            .map(|p| (p.object_index, p.offset, p.stride))
            .collect();
        (
            Self {
                width: buffer.width,
                height: buffer.height,
                fourcc: buffer.fourcc,
                objects,
                planes,
            },
            descriptors,
        )
    }
    pub(crate) fn import(self, descriptors: Vec<OwnedFd>) -> Result<VaapiDmabuf> {
        ensure!(
            descriptors.len() == self.objects.len(),
            "wrong DMA-BUF descriptor count"
        );
        let objects = self
            .objects
            .into_iter()
            .zip(descriptors)
            .map(|((size, modifier), file_descriptor)| VaapiDmabufObject {
                file_descriptor,
                size,
                modifier,
            })
            .collect();
        let planes = self
            .planes
            .into_iter()
            .map(|(object_index, offset, stride)| VaapiDmabufPlane {
                object_index,
                offset,
                stride,
            })
            .collect();
        VaapiDmabuf::try_new(self.width, self.height, self.fourcc, objects, planes)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Input {
    Register(usize, Layout),
    Reuse(usize),
    Pixels(u32, u32),
}

#[derive(PartialEq)]
struct Identity {
    objects: Vec<(u64, u64)>,
    layout: Layout,
}

#[derive(Default)]
pub(crate) struct Registry {
    slots: Vec<Identity>,
    next: usize,
}

impl Registry {
    pub(crate) fn export(&mut self, input: VaapiEncodeInput) -> Result<(Input, Vec<OwnedFd>)> {
        match input {
            VaapiEncodeInput::PackedBgra {
                width,
                height,
                pixels,
            } => {
                ensure!(
                    pixel_bytes(width, height)? == pixels.len(),
                    "invalid packed input length"
                );
                Ok((Input::Pixels(width, height), vec![sealed(&pixels)?]))
            }
            VaapiEncodeInput::Dmabuf(buffer) => {
                let (layout, descriptors) = Layout::export(buffer);
                let objects = descriptors
                    .iter()
                    .map(|fd| {
                        let stat = fstat(fd)?;
                        Ok((stat.st_dev, stat.st_ino))
                    })
                    .collect::<Result<_>>()?;
                let identity = Identity { objects, layout };
                if let Some(index) = self.slots.iter().position(|slot| slot == &identity) {
                    return Ok((Input::Reuse(index), Vec::new()));
                }
                let index = self.next;
                self.next = (index + 1) % SLOTS;
                let input = Input::Register(index, identity.layout.clone());
                if index == self.slots.len() {
                    self.slots.push(identity);
                } else {
                    self.slots[index] = identity;
                }
                Ok((input, descriptors))
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Imports(Vec<VaapiDmabuf>);

impl Imports {
    pub(crate) fn resolve(
        &mut self,
        input: Input,
        descriptors: Vec<OwnedFd>,
    ) -> Result<VaapiEncodeInput> {
        let slot = match input {
            Input::Register(index, layout) => {
                ensure!(
                    index <= self.0.len() && index < SLOTS,
                    "invalid DMA-BUF registration"
                );
                let buffer = layout.import(descriptors)?;
                if index == self.0.len() {
                    self.0.push(buffer);
                } else {
                    self.0[index] = buffer;
                }
                index
            }
            Input::Reuse(index) => {
                ensure!(descriptors.is_empty(), "descriptors on DMA-BUF reuse");
                index
            }
            Input::Pixels(width, height) => {
                let [fd] = descriptors
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("expected packed pixel file"))?;
                let mut file = File::from(fd);
                let len = pixel_bytes(width, height)?;
                ensure!(
                    file.metadata()?.len() == len as u64,
                    "packed input length mismatch"
                );
                let mut pixels = vec![0; len];
                file.read_exact(&mut pixels)?;
                return Ok(VaapiEncodeInput::PackedBgra {
                    width,
                    height,
                    pixels,
                });
            }
        };
        let buffer = self.0.get(slot).context("unregistered DMA-BUF")?;
        Ok(VaapiEncodeInput::Dmabuf(buffer.try_clone()?))
    }
}

fn pixel_bytes(width: u32, height: u32) -> Result<usize> {
    let bytes = width
        .checked_mul(height)
        .and_then(|area| area.checked_mul(4))
        .context("packed input too large")?;
    Ok(usize::try_from(bytes)?)
}

pub(crate) fn sealed(payload: &[u8]) -> Result<OwnedFd> {
    let mut file = File::from(memfd_create(
        "weld-media-input",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?);
    file.write_all(payload)?;
    file.rewind()?;
    fcntl_add_seals(
        &file,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(file.into())
}
