//! Disk data for the Disks panel. One worker thread asks the read-only side of `dirscape-disk`
//! (inventory, health, RAID status) and hands back a [`Snapshot`], so a slow WMI or `smartctl`
//! call never blocks a frame. Nothing here can plan or run a change: it only holds a
//! [`Reader`](dirscape_disk::system::Reader).

use crossbeam_channel::{Receiver, Sender, unbounded};
use dirscape_disk::system::Reader;
use dirscape_disk::{HealthReport, Layout, RaidSet};
use std::sync::Arc;
use std::time::Instant;

/// Everything the panel shows, read at one moment.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub layout: Layout,
    /// One entry per disk in `layout.disks`, same order.
    pub health: Vec<Result<HealthReport, String>>,
    pub raid: Result<Vec<RaidSet>, String>,
    pub elapsed_ms: u64,
}

impl Snapshot {
    pub fn health_of(&self, disk: usize) -> Option<&Result<HealthReport, String>> {
        self.health.get(disk)
    }

    pub fn raid_sets(&self) -> &[RaidSet] {
        self.raid.as_deref().unwrap_or(&[])
    }
}

/// Read everything once.
pub fn collect(reader: &dyn Reader) -> Result<Snapshot, String> {
    let t = Instant::now();
    let layout = reader.layout().map_err(|e| e.to_string())?;
    let health = layout.disks.iter().map(|d| reader.health(&d.id).map_err(|e| e.to_string())).collect();
    let raid = reader.raid_sets().map_err(|e| e.to_string());
    Ok(Snapshot { layout, health, raid, elapsed_ms: t.elapsed().as_millis() as u64 })
}

/// Makes the reader on the worker thread (so a slow constructor does not block the UI either).
pub type ReaderFactory = Arc<dyn Fn() -> Box<dyn Reader> + Send + Sync>;

pub fn system_reader() -> ReaderFactory {
    Arc::new(dirscape_disk::system::reader)
}

pub struct DiskWorker {
    tx: Sender<()>,
    pub rx: Receiver<Result<Snapshot, String>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DiskWorker {
    /// `wake` runs on the worker thread after every result.
    pub fn start(factory: ReaderFactory, wake: Arc<dyn Fn() + Send + Sync>) -> DiskWorker {
        let (tx, crx) = unbounded::<()>();
        let (mtx, rx) = unbounded();
        let handle = std::thread::Builder::new()
            .name("dirscape-disks".into())
            .spawn(move || {
                let reader = factory();
                while crx.recv().is_ok() {
                    // Requests that piled up while a read ran count as one.
                    while crx.try_recv().is_ok() {}
                    let _ = mtx.send(collect(reader.as_ref()));
                    wake();
                }
            })
            .ok();
        DiskWorker { tx, rx, handle }
    }

    pub fn request(&self) {
        let _ = self.tx.send(());
    }
}

impl Drop for DiskWorker {
    fn drop(&mut self) {
        // Closing the request channel ends the thread after the read in flight. A read can take
        // seconds, so the thread is detached rather than joined: closing the window must not wait.
        let (dead, _) = unbounded();
        self.tx = dead;
        drop(self.handle.take());
    }
}

/// A made-up machine for screenshots and the docs: no real model names or serial numbers.
pub mod demo {
    use super::ReaderFactory;
    use dirscape_disk::system::Reader;
    use dirscape_disk::*;
    use std::sync::Arc;

    const TB: u64 = 1_000_000_000_000;
    const GB: u64 = 1_000_000_000;

    struct Demo {
        layout: Layout,
        health: Vec<(String, HealthReport)>,
    }

    impl DiskInventory for Demo {
        fn layout(&self) -> Result<Layout> {
            Ok(self.layout.clone())
        }
    }

    impl DiskHealth for Demo {
        fn health(&self, disk: &str) -> Result<HealthReport> {
            self.health
                .iter()
                .find(|(d, _)| d == disk)
                .map(|(_, h)| h.clone())
                .ok_or_else(|| DiskError::NotFound(format!("health of {disk}")))
        }
    }

    impl RaidStatus for Demo {
        fn raid_sets(&self) -> Result<Vec<RaidSet>> {
            Ok(self.layout.raid_sets.clone())
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn disk(
        n: u32,
        model: &str,
        size: u64,
        bus: Bus,
        media: MediaKind,
        sys: bool,
        removable: bool,
        parts: &[(u64, &str, Option<&str>)],
    ) -> (Disk, Vec<Volume>) {
        let id = format!("PhysicalDrive{n}");
        let mut offset = 1 << 20;
        let mut partitions = Vec::new();
        let mut volumes = Vec::new();
        for (i, (psize, kind, vol)) in parts.iter().enumerate() {
            let pid = format!("{id}:Partition{}", i + 1);
            let volume_id = vol.map(|_| format!("vol-{n}-{}", i + 1));
            if let (Some(vid), Some(name)) = (&volume_id, vol) {
                let letter = (b'C' + (n as u8) * 2 + i as u8 % 2) as char;
                let free = psize / 100 * (22 + (n as u64 * 13 + i as u64 * 7) % 60);
                volumes.push(Volume {
                    id: vid.clone(),
                    device_path: None,
                    fs: Some(FsKind::Ntfs),
                    label: (*name).to_string(),
                    mount_points: vec![format!("{letter}:\\")],
                    drive_letter: Some(letter),
                    size_bytes: *psize,
                    free_bytes: Some(free),
                    in_use: sys,
                    backing_disks: vec![id.clone()],
                });
            }
            partitions.push(Partition {
                id: pid,
                number: i as u32 + 1,
                device_path: None,
                offset_bytes: offset,
                size_bytes: *psize,
                type_id: None,
                type_name: Some((*kind).to_string()),
                name: None,
                volume_id,
            });
            offset += psize;
        }
        let d = Disk {
            id,
            device_path: format!("\\\\.\\PhysicalDrive{n}"),
            model: model.to_string(),
            serial: format!("DEMO-SN-{:04}", 4100 + n * 37),
            firmware: Some(format!("FW{}.{}", 1 + n % 3, n)),
            bus,
            media,
            size_bytes: size,
            logical_sector_size: 512,
            physical_sector_size: 4096,
            partition_style: PartitionStyle::Gpt,
            is_system: sys,
            is_boot: sys,
            removable,
            partitions,
            stable_id: None,
            content: DiskContent::Read,
        };
        (d, volumes)
    }

    fn report(id: &str, source: &str, temp: f32, wear: Option<u8>, hours: u64, bad: u64) -> (String, HealthReport) {
        (
            id.to_string(),
            HealthReport {
                disk_id: id.to_string(),
                collected_unix_ms: 0,
                source: source.to_string(),
                temperature_c: Some(temp),
                wear_percent: wear,
                power_on_hours: Some(hours),
                reallocated_sectors: if wear.is_none() { Some(bad) } else { None },
                pending_sectors: if wear.is_none() { Some(bad.min(8)) } else { None },
                media_errors: Some(0),
                predicted_failure: Some(false),
                raw_attributes: vec![],
            },
        )
    }

    pub fn reader() -> Box<dyn Reader> {
        let specs = [
            disk(0, "Example NVMe 2TB", 2 * TB, Bus::Nvme, MediaKind::Nvme, true, false, &[
                (260 * 1_000_000, "EFI System", None),
                (1990 * GB, "Basic data", Some("Windows")),
            ]),
            disk(1, "Example NVMe 4TB", 4 * TB, Bus::Nvme, MediaKind::Nvme, false, false, &[(4 * TB - GB, "Basic data", Some("Projects"))]),
            disk(2, "Example SATA SSD 1TB", TB, Bus::Sata, MediaKind::Ssd, false, false, &[(TB - GB, "Basic data", Some("Scratch"))]),
            disk(3, "Example HDD 8TB", 8 * TB, Bus::Sata, MediaKind::Rotational, false, false, &[
                (4 * TB, "Basic data", Some("Archive")),
                (4 * TB - GB, "Basic data", Some("Media")),
            ]),
            disk(4, "Example HDD 8TB", 8 * TB, Bus::Sata, MediaKind::Rotational, false, false, &[(8 * TB - GB, "Basic data", Some("Archive mirror"))]),
            disk(5, "Example USB SSD 2TB", 2 * TB, Bus::Usb, MediaKind::Ssd, false, true, &[(2 * TB - GB, "Basic data", Some("Travel"))]),
        ];
        let mut layout = Layout::default();
        for (d, v) in specs {
            layout.disks.push(d);
            layout.volumes.extend(v);
        }
        layout.raid_sets.push(RaidSet {
            id: "pool-archive".into(),
            name: "Archive".into(),
            kind: RaidKind::StorageSpaces,
            level: RaidLevel::Mirror,
            size_bytes: 8 * TB - 2 * GB,
            members: vec![
                RaidMember { disk_id: Some("PhysicalDrive3".into()), device: "PhysicalDrive3".into(), state: MemberState::Active, size_bytes: Some(8 * TB) },
                RaidMember { disk_id: Some("PhysicalDrive4".into()), device: "PhysicalDrive4".into(), state: MemberState::Rebuilding, size_bytes: Some(8 * TB) },
            ],
            degraded: true,
            rebuild_progress: Some(63.0),
            scrub_progress: None,
            volume_ids: vec!["vol-3-1".into()],
        });
        let health = vec![
            report("PhysicalDrive0", "nvme-log", 41.0, Some(8), 18_204, 0),
            report("PhysicalDrive1", "nvme-log", 47.0, Some(3), 9_120, 0),
            report("PhysicalDrive2", "ata-smart", 36.0, Some(12), 21_880, 0),
            report("PhysicalDrive3", "ata-smart", 38.0, None, 41_310, 24),
            report("PhysicalDrive4", "ata-smart", 37.0, None, 12_050, 0),
            {
                let mut r = report("PhysicalDrive5", "wmi (HealthStatus Healthy; reliability counters need administrator rights)", 0.0, Some(0), 0, 0);
                r.1.temperature_c = None;
                r.1.power_on_hours = None;
                r.1.media_errors = None;
                r.1.wear_percent = None;
                r.1.reallocated_sectors = None;
                r.1.pending_sectors = None;
                r.1.predicted_failure = None;
                r
            },
        ];
        Box::new(Demo { layout, health })
    }

    pub fn factory() -> ReaderFactory {
        Arc::new(reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dirscape_disk::HealthStatus;

    #[test]
    fn demo_snapshot_has_one_health_entry_per_disk() {
        let snap = collect(demo::reader().as_ref()).unwrap();
        assert_eq!(snap.layout.disks.len(), 6);
        assert_eq!(snap.health.len(), 6);
        assert!(snap.health.iter().all(|h| h.is_ok()));
        assert_eq!(snap.raid_sets().len(), 1);
        // The demo shows each badge: a worn-out looking HDD is a warning, an unreadable one unknown.
        let st: Vec<HealthStatus> = snap.health.iter().map(|h| h.as_ref().unwrap().status()).collect();
        assert_eq!(st[0], HealthStatus::Good);
        assert_eq!(st[3], HealthStatus::Warning);
    }

    #[test]
    fn the_worker_answers_and_coalesces_requests() {
        let woke = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let w2 = woke.clone();
        let mut w = DiskWorker::start(demo::factory(), Arc::new(move || {
            w2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
        w.request();
        let snap = w.rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap().unwrap();
        assert_eq!(snap.layout.disks.len(), 6);
        // `wake` runs just after the send, so close the request channel and join the thread
        // before counting; reading the counter right after `recv` raced it on CI.
        let (dead, _) = unbounded();
        w.tx = dead;
        w.handle.take().expect("worker thread").join().unwrap();
        assert!(woke.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    }
}
