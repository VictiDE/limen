//! What limen holds on the GPU, item by item: the accounting behind the
//! debug socket's `gpu-memory` and the report `SIGUSR2` writes
//! (`docs/memory.md`, "Video memory").
//!
//! Nothing is tracked while limen runs. Every texture and buffer limen
//! makes goes through [`texture`] or [`buffer`], which give it a label that
//! says what it is: `limen|KIND|OWNER|WHAT|FORMAT|SIZE|MIPS`. wgpu's
//! allocator (gpu-allocator) keeps each allocation's label, offset and size
//! and every memory block it took from the driver anyway; a report reads
//! them ([`wgpu::Device::generate_allocator_report`]) and parses the labels
//! back, so its items add up to the allocator's own total by construction,
//! and what is not limen's (wgpu's staging buffers, its zero buffer) shows
//! under its own name. The cost is a formatted label when something is
//! made, and nothing at rest.
//!
//! Memory the allocator does not hand out is registered by its maker
//! ([`ExternalMemory::add`], a token that unregisters when dropped): the DRM
//! backend's scan-out images (allocated by limen itself, on the card),
//! client dmabufs imported (the clients' memory: counted, not ours to
//! shrink), dmabufs a screen capture draws into (the capturing client's).
//! A nested backend's swapchain images belong to the driver and are not
//! seen at all.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Value, json};

/// What an allocation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    /// An output's frame: the working image, the glass ladder, the
    /// output's own images where limen makes them.
    Output,
    /// Glass: the material pass's buffers (instances, group members,
    /// uniforms of client shaders).
    Material,
    /// Window animations drawn through shaders: their offscreen layers.
    Effects,
    /// A client surface's pixels (an shm buffer copied to the GPU).
    Surface,
    /// The pointer's image.
    Cursor,
    /// Screen capture: a window drawn alone, staging images, readbacks.
    Capture,
    /// Images the display scans out (the DRM backend's).
    Scanout,
    /// Pipelines' and passes' small buffers that live as long as the
    /// renderer.
    Renderer,
    /// The damage check's reference images (`LIMEN_VERIFY_DAMAGE`).
    Verify,
    /// Benchmarks, readbacks of screenshots and tests.
    Debug,
}

impl Kind {
    pub const ALL: [Kind; 10] = [
        Kind::Output,
        Kind::Material,
        Kind::Effects,
        Kind::Surface,
        Kind::Cursor,
        Kind::Capture,
        Kind::Scanout,
        Kind::Renderer,
        Kind::Verify,
        Kind::Debug,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Output => "output",
            Kind::Material => "material",
            Kind::Effects => "effects",
            Kind::Surface => "surface",
            Kind::Cursor => "cursor",
            Kind::Capture => "capture",
            Kind::Scanout => "scanout",
            Kind::Renderer => "renderer",
            Kind::Verify => "verify",
            Kind::Debug => "debug",
        }
    }

    fn parse(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == name)
    }
}

/// The label of a texture: what the report reads back.
pub fn texture_label(
    kind: Kind,
    owner: &str,
    what: &str,
    desc: &wgpu::TextureDescriptor<'_>,
) -> String {
    format!(
        "limen|{}|{}|{}|{:?}|{}x{}|{}",
        kind.name(),
        clean(owner),
        clean(what),
        desc.format,
        desc.size.width,
        desc.size.height,
        desc.mip_level_count,
    )
}

/// The label of a buffer.
pub fn buffer_label(kind: Kind, owner: &str, what: &str, size: u64) -> String {
    format!(
        "limen|{}|{}|{}|buffer|{size}|1",
        kind.name(),
        clean(owner),
        clean(what)
    )
}

fn clean(s: &str) -> String {
    s.replace('|', "/")
}

/// Makes a texture labelled for the report; `desc.label` is replaced.
pub fn texture(
    device: &wgpu::Device,
    kind: Kind,
    owner: &str,
    what: &str,
    desc: &wgpu::TextureDescriptor<'_>,
) -> wgpu::Texture {
    let label = texture_label(kind, owner, what, desc);
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(&label),
        ..*desc
    })
}

/// Makes a buffer labelled for the report; `desc.label` is replaced.
pub fn buffer(
    device: &wgpu::Device,
    kind: Kind,
    owner: &str,
    what: &str,
    desc: &wgpu::BufferDescriptor<'_>,
) -> wgpu::Buffer {
    let label = buffer_label(kind, owner, what, desc.size);
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(&label),
        ..*desc
    })
}

/// Makes a buffer filled with its contents, labelled for the report;
/// `desc.label` is replaced.
pub fn buffer_init(
    device: &wgpu::Device,
    kind: Kind,
    owner: &str,
    what: &str,
    desc: &wgpu::util::BufferInitDescriptor<'_>,
) -> wgpu::Buffer {
    use wgpu::util::DeviceExt as _;
    let label = buffer_label(kind, owner, what, desc.contents.len() as u64);
    device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some(&label),
        ..*desc
    })
}

/// One item of memory outside wgpu's allocator.
#[derive(Debug, Clone, PartialEq)]
pub struct External {
    pub kind: Kind,
    pub owner: String,
    pub what: String,
    pub format: String,
    pub size: (u32, u32),
    pub bytes: u64,
    /// Allocated by limen (on the card: limen's video memory), or a
    /// client's memory limen only imports.
    pub ours: bool,
}

/// Memory outside wgpu's allocator, registered by whoever holds it.
#[derive(Debug, Default)]
pub struct ExternalMemory {
    next: AtomicU64,
    items: Mutex<BTreeMap<u64, External>>,
}

/// Unregisters its item when dropped.
#[derive(Debug)]
pub struct ExternalToken {
    registry: Arc<ExternalMemory>,
    id: u64,
}

impl Drop for ExternalToken {
    fn drop(&mut self) {
        self.registry.items.lock().unwrap().remove(&self.id);
    }
}

impl ExternalMemory {
    /// Registers `item` for as long as the token lives.
    pub fn add(self: &Arc<Self>, item: External) -> ExternalToken {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.items.lock().unwrap().insert(id, item);
        ExternalToken {
            registry: Arc::clone(self),
            id,
        }
    }

    pub fn items(&self) -> Vec<External> {
        self.items.lock().unwrap().values().cloned().collect()
    }
}

/// The bytes of a `width` × `height` image of `bytes_per_pixel`.
pub fn image_bytes(size: (u32, u32), bytes_per_pixel: u64) -> u64 {
    u64::from(size.0) * u64::from(size.1) * bytes_per_pixel
}

/// One allocation, its label read back.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// `None`: not limen's own label (wgpu's internal buffers).
    pub kind: Option<Kind>,
    pub owner: String,
    pub what: String,
    pub format: String,
    pub size: String,
    pub mips: u32,
    pub bytes: u64,
    pub block: usize,
}

impl Item {
    fn parse(name: &str, bytes: u64, block: usize) -> Self {
        let parts: Vec<&str> = name.split('|').collect();
        match parts.as_slice() {
            ["limen", kind, owner, what, format, size, mips] if Kind::parse(kind).is_some() => {
                Self {
                    kind: Kind::parse(kind),
                    owner: (*owner).to_string(),
                    what: (*what).to_string(),
                    format: (*format).to_string(),
                    size: (*size).to_string(),
                    mips: mips.parse().unwrap_or(1),
                    bytes,
                    block,
                }
            }
            _ => Self {
                kind: None,
                owner: "wgpu".to_string(),
                what: name.to_string(),
                format: String::new(),
                size: String::new(),
                mips: 1,
                bytes,
                block,
            },
        }
    }

    fn kind_name(&self) -> &'static str {
        self.kind.map_or("wgpu", Kind::name)
    }
}

/// One memory block the allocator took from the driver.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub size: u64,
    pub used: u64,
    pub allocations: usize,
    /// The largest range of the block nothing is placed in.
    pub largest_free: u64,
}

/// What a report says (see the module documentation).
#[derive(Debug, Clone)]
pub struct Report {
    pub device: String,
    pub items: Vec<Item>,
    pub blocks: Vec<Block>,
    pub external: Vec<External>,
    pub allocated: u64,
    pub reserved: u64,
    /// wgpu's own counters of texture and buffer bytes (a cross-check:
    /// they count what was asked for, the allocator what it placed).
    pub counted_textures: u64,
    pub counted_buffers: u64,
}

/// What items of one line of the table share: kind, owner, purpose,
/// format, size and mips.
type GroupKey = (Option<Kind>, String, String, String, String, u32);

impl Report {
    /// Reads the allocator and the external registry of `gpu`.
    pub fn of(gpu: &super::GpuDevice) -> Self {
        let counters = gpu.device.get_internal_counters().hal;
        let mut items = Vec::new();
        let mut blocks = Vec::new();
        let (mut allocated, mut reserved) = (0, 0);
        if let Some(report) = gpu.device.generate_allocator_report() {
            allocated = report.total_allocated_bytes;
            reserved = report.total_reserved_bytes;
            for (b, block) in report.blocks.iter().enumerate() {
                let mut ranges: Vec<(u64, u64)> = report.allocations[block.allocations.clone()]
                    .iter()
                    .map(|a| (a.offset, a.size))
                    .collect();
                ranges.sort_unstable();
                let mut largest_free = 0;
                let mut at = 0;
                for (offset, size) in &ranges {
                    largest_free = largest_free.max(offset.saturating_sub(at));
                    at = at.max(offset + size);
                }
                largest_free = largest_free.max(block.size.saturating_sub(at));
                blocks.push(Block {
                    size: block.size,
                    used: ranges.iter().map(|r| r.1).sum(),
                    allocations: ranges.len(),
                    largest_free,
                });
                for a in &report.allocations[block.allocations.clone()] {
                    items.push(Item::parse(&a.name, a.size, b));
                }
            }
        }
        items.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.what.cmp(&b.what)));
        Self {
            device: format!("{} ({})", gpu.info.name, gpu.info.driver),
            items,
            blocks,
            external: gpu.external.items(),
            allocated,
            reserved,
            counted_textures: counters.texture_memory.read() as u64,
            counted_buffers: counters.buffer_memory.read() as u64,
        }
    }

    /// Bytes by kind, from the allocator (`wgpu` for what is not limen's).
    pub fn by_kind(&self) -> Vec<(&'static str, u64, usize)> {
        let mut totals: BTreeMap<&'static str, (u64, usize)> = BTreeMap::new();
        for item in &self.items {
            let t = totals.entry(item.kind_name()).or_default();
            t.0 += item.bytes;
            t.1 += 1;
        }
        let mut out: Vec<_> = totals.into_iter().map(|(k, (b, n))| (k, b, n)).collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.1));
        out
    }

    /// Bytes of limen's own items of `kind`.
    pub fn bytes_of(&self, kind: Kind) -> u64 {
        self.items
            .iter()
            .filter(|i| i.kind == Some(kind))
            .map(|i| i.bytes)
            .sum()
    }

    /// limen's memory on the card: the allocator's blocks and what limen
    /// allocated outside them.
    pub fn ours_total(&self) -> u64 {
        self.reserved
            + self
                .external
                .iter()
                .filter(|e| e.ours)
                .map(|e| e.bytes)
                .sum::<u64>()
    }

    /// Items with the same kind, owner, purpose, format, size and mips,
    /// counted: what the table lists.
    fn grouped(&self) -> Vec<(Item, usize)> {
        let mut groups: Vec<(Item, usize)> = Vec::new();
        let mut index: HashMap<GroupKey, usize> = HashMap::new();
        for item in &self.items {
            let key = (
                item.kind,
                item.owner.clone(),
                item.what.clone(),
                item.format.clone(),
                item.size.clone(),
                item.mips,
            );
            match index.get(&key) {
                Some(&g) => {
                    groups[g].0.bytes += item.bytes;
                    groups[g].1 += 1;
                }
                None => {
                    index.insert(key, groups.len());
                    groups.push((item.clone(), 1));
                }
            }
        }
        groups.sort_by_key(|a| std::cmp::Reverse(a.0.bytes));
        groups
    }

    pub fn json(&self) -> Value {
        let free: u64 = self
            .blocks
            .iter()
            .map(|b| b.size - b.used.min(b.size))
            .sum();
        json!({
            "device": self.device,
            "allocator": {
                "reserved": self.reserved,
                "allocated": self.allocated,
                "free_in_blocks": free,
                "largest_free": self.blocks.iter().map(|b| b.largest_free).max().unwrap_or(0),
                "blocks": self.blocks.iter().map(|b| json!({
                    "size": b.size,
                    "used": b.used,
                    "allocations": b.allocations,
                    "largest_free": b.largest_free,
                })).collect::<Vec<_>>(),
            },
            "by_kind": self.by_kind().iter().map(|(k, b, n)| json!({
                "kind": k, "bytes": b, "count": n,
            })).collect::<Vec<_>>(),
            "items": self.items.iter().map(|i| json!({
                "kind": i.kind_name(),
                "owner": i.owner,
                "what": i.what,
                "format": i.format,
                "size": i.size,
                "mips": i.mips,
                "bytes": i.bytes,
                "block": i.block,
            })).collect::<Vec<_>>(),
            "external": self.external.iter().map(|e| json!({
                "kind": e.kind.name(),
                "owner": e.owner,
                "what": e.what,
                "format": e.format,
                "size": format!("{}x{}", e.size.0, e.size.1),
                "bytes": e.bytes,
                "ours": e.ours,
            })).collect::<Vec<_>>(),
            "ours_total": self.ours_total(),
            "check": {
                "items_sum": self.items.iter().map(|i| i.bytes).sum::<u64>(),
                "allocated": self.allocated,
                "wgpu_counted_textures": self.counted_textures,
                "wgpu_counted_buffers": self.counted_buffers,
            },
        })
    }

    /// The report as text for people: totals, then every item, largest
    /// first.
    pub fn table(&self) -> String {
        let mib = |b: u64| b as f64 / (1024.0 * 1024.0);
        let mut out = String::new();
        let free: u64 = self
            .blocks
            .iter()
            .map(|b| b.size - b.used.min(b.size))
            .sum();
        let largest_free = self
            .blocks
            .iter()
            .map(|b| b.largest_free)
            .max()
            .unwrap_or(0);
        let ours_outside: u64 = self
            .external
            .iter()
            .filter(|e| e.ours)
            .map(|e| e.bytes)
            .sum();
        let clients: Vec<&External> = self.external.iter().filter(|e| !e.ours).collect();
        let _ = writeln!(out, "limen's GPU memory on {}", self.device);
        let _ = writeln!(
            out,
            "limen holds {:.1} MiB: {:.1} MiB in the allocator's {} blocks ({:.1} used, {:.1} free, \
             largest free range {:.1}) and {:.1} MiB it allocated itself (scan-out images)",
            mib(self.ours_total()),
            mib(self.reserved),
            self.blocks.len(),
            mib(self.allocated),
            mib(free),
            mib(largest_free),
            mib(ours_outside),
        );
        let _ = writeln!(
            out,
            "clients' dmabufs limen reads: {} ({:.1} MiB, the clients' memory, not counted above)",
            clients.len(),
            mib(clients.iter().map(|e| e.bytes).sum()),
        );
        let _ = writeln!(
            out,
            "not counted anywhere here: the driver's own memory (contexts, pipelines, command \
             buffers) and a nested backend's swapchain"
        );
        let _ = writeln!(out, "\nby kind (allocator)          MiB  items");
        for (kind, bytes, n) in self.by_kind() {
            let _ = writeln!(out, "  {kind:<24} {:>8.1} {n:>6}", mib(bytes));
        }
        let _ = writeln!(
            out,
            "\nitems (allocator; equal ones counted)\n  {:<9} {:<28} {:<28} {:<20} {:<11} {:>4} {:>3} {:>8}",
            "kind", "owner", "what", "format", "size", "mips", "n", "MiB"
        );
        for (item, n) in self.grouped() {
            let _ = writeln!(
                out,
                "  {:<9} {:<28} {:<28} {:<20} {:<11} {:>4} {:>3} {:>8.2}",
                item.kind_name(),
                cut(&item.owner, 28),
                cut(&item.what, 28),
                cut(&item.format, 20),
                item.size,
                item.mips,
                n,
                mib(item.bytes),
            );
        }
        if !self.external.is_empty() {
            let _ = writeln!(out, "\noutside the allocator");
            for e in &self.external {
                let _ = writeln!(
                    out,
                    "  {:<9} {:<28} {:<28} {:<20} {:<11} {:>8.2} {}",
                    e.kind.name(),
                    cut(&e.owner, 28),
                    cut(&e.what, 28),
                    cut(&e.format, 20),
                    format!("{}x{}", e.size.0, e.size.1),
                    mib(e.bytes),
                    if e.ours { "limen's" } else { "a client's" },
                );
            }
        }
        let _ = writeln!(
            out,
            "\nblocks        MiB     used     free  largest free  allocations"
        );
        for (i, b) in self.blocks.iter().enumerate() {
            let _ = writeln!(
                out,
                "  {i:>3} {:>10.1} {:>8.1} {:>8.1} {:>13.1} {:>12}",
                mib(b.size),
                mib(b.used),
                mib(b.size - b.used.min(b.size)),
                mib(b.largest_free),
                b.allocations
            );
        }
        let _ = writeln!(
            out,
            "\ncheck: items {:.2} MiB = allocated {:.2} MiB; wgpu counted {:.2} MiB of textures and \
             {:.2} MiB of buffers",
            mib(self.items.iter().map(|i| i.bytes).sum()),
            mib(self.allocated),
            mib(self.counted_textures),
            mib(self.counted_buffers),
        );
        out
    }
}

/// Writes the report next to `socket` (`SIGUSR2`): `SOCKET.gpu-memory.txt`
/// (the table) and `SOCKET.gpu-memory.json`, mode 0600, replaced whole.
/// Returns the table's path.
pub fn write_report(
    gpu: &super::GpuDevice,
    socket: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    // What wgpu let go of is freed first, so the report is what is held.
    gpu.poll();
    let report = Report::of(gpu);
    let path = |ext: &str| {
        let mut p = socket.as_os_str().to_owned();
        p.push(ext);
        std::path::PathBuf::from(p)
    };
    let write = |target: &std::path::Path, bytes: &[u8]| -> std::io::Result<()> {
        let mut tmp = target.as_os_str().to_owned();
        tmp.push(".new");
        let tmp = std::path::PathBuf::from(tmp);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        std::fs::rename(&tmp, target)
    };
    let table = path(".gpu-memory.txt");
    write(&table, report.table().as_bytes())?;
    write(
        &path(".gpu-memory.json"),
        serde_json::to_string_pretty(&report.json())
            .unwrap_or_default()
            .as_bytes(),
    )?;
    Ok(table)
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n - 1).collect();
        t.push('~');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_read_back() {
        let desc = wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 1920,
                height: 1088,
                depth_or_array_layers: 1,
            },
            mip_level_count: 7,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        };
        let label = texture_label(Kind::Output, "DP-1|x", "chain A", &desc);
        let item = Item::parse(&label, 42, 3);
        assert_eq!(item.kind, Some(Kind::Output));
        assert_eq!(item.owner, "DP-1/x");
        assert_eq!(item.what, "chain A");
        assert_eq!(item.format, "Rgba16Float");
        assert_eq!(item.size, "1920x1088");
        assert_eq!(item.mips, 7);
        assert_eq!((item.bytes, item.block), (42, 3));
        let other = Item::parse("(wgpu internal) Staging", 7, 0);
        assert_eq!(other.kind, None);
        assert_eq!(other.kind_name(), "wgpu");
        let b = Item::parse(
            &buffer_label(Kind::Material, "renderer", "globals", 256),
            256,
            0,
        );
        assert_eq!(
            (b.kind, b.format.as_str(), b.size.as_str()),
            (Some(Kind::Material), "buffer", "256")
        );
    }

    #[test]
    fn external_items_go_with_their_token() {
        let registry = Arc::new(ExternalMemory::default());
        let item = External {
            kind: Kind::Scanout,
            owner: "DP-1".into(),
            what: "scan-out image".into(),
            format: "XRGB8888".into(),
            size: (1920, 1080),
            bytes: image_bytes((1920, 1080), 4),
            ours: true,
        };
        let token = registry.add(item.clone());
        let other = registry.add(External {
            ours: false,
            ..item.clone()
        });
        assert_eq!(registry.items().len(), 2);
        drop(token);
        assert_eq!(
            registry.items(),
            vec![External {
                ours: false,
                ..item
            }]
        );
        drop(other);
        assert!(registry.items().is_empty());
    }
}
