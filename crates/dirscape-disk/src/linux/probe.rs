//! Pure-Rust superblock probing and partition table parsing (the blkid part of the backend).
//!
//! Everything works on a `read(offset, len)` closure so the tests feed in-memory images.

use crate::model::{FsKind, PartitionStyle};

/// What a signature scan found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsProbe {
    pub kind: FsKind,
    pub label: String,
    pub uuid: Option<String>,
}

/// Reads up to `len` bytes at `offset`; `None` when the device cannot be read there.
pub type ReadAt<'a> = &'a dyn Fn(u64, usize) -> Option<Vec<u8>>;

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn le64(b: &[u8], o: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(a)
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim_end().to_string()
}

fn uuid_be(b: &[u8]) -> Option<String> {
    if b.len() < 16 || b[..16].iter().all(|&c| c == 0) {
        return None;
    }
    let h: Vec<String> = b[..16].iter().map(|c| format!("{c:02x}")).collect();
    Some(format!(
        "{}-{}-{}-{}-{}",
        h[0..4].concat(),
        h[4..6].concat(),
        h[6..8].concat(),
        h[8..10].concat(),
        h[10..16].concat()
    ))
}

/// Identify a file system or container signature at the start of the device.
pub fn probe_fs(read: ReadAt<'_>) -> Option<FsProbe> {
    let head = read(0, 4096)?;
    if head.len() < 1024 {
        return None;
    }

    // Containers first: a RAID or LVM member can hold stale file system bytes.
    if let Some(sb) = read(4096, 256)
        && sb.len() >= 4
        && le32(&sb, 0) == 0xa92b_4efc
    {
        return Some(FsProbe {
            kind: FsKind::MdMember,
            label: String::new(),
            uuid: None,
        });
    }
    for sector in 0..4usize {
        let o = sector * 512;
        if head.len() >= o + 32 && &head[o..o + 8] == b"LABELONE" && &head[o + 24..o + 32] == b"LVM2 001"
        {
            return Some(FsProbe {
                kind: FsKind::LvmPv,
                label: String::new(),
                uuid: None,
            });
        }
    }
    if head.starts_with(b"LUKS\xba\xbe") {
        return Some(FsProbe {
            kind: FsKind::Other("crypto_LUKS".into()),
            label: String::new(),
            uuid: None,
        });
    }

    if &head[3..11] == b"EXFAT   " {
        return Some(FsProbe {
            kind: FsKind::Exfat,
            label: String::new(),
            uuid: None,
        });
    }
    if &head[3..11] == b"NTFS    " {
        return Some(FsProbe {
            kind: FsKind::Ntfs,
            label: String::new(),
            uuid: Some(format!("{:016X}", le64(&head, 72))),
        });
    }
    if head.starts_with(b"XFSB") {
        return Some(FsProbe {
            kind: FsKind::Xfs,
            label: cstr(&head[108..120]),
            uuid: uuid_be(&head[32..48]),
        });
    }
    if let Some(p) = probe_fat(&head) {
        return Some(p);
    }

    // ext2/3/4: superblock at 1024.
    if head.len() >= 1024 + 136 && le16(&head, 1024 + 56) == 0xEF53 {
        let compat = le32(&head, 1024 + 92);
        let incompat = le32(&head, 1024 + 96);
        let ro_compat = le32(&head, 1024 + 100);
        let ext4_incompat = 0x40 | 0x80 | 0x200 | 0x2000 | 0x4000; // extents, 64bit, flex_bg, ea_inode, dirdata
        let ext4_ro = 0x8 | 0x10 | 0x20 | 0x40 | 0x400; // huge_file, gdt_csum, dir_nlink, extra_isize, metadata_csum
        let kind = if incompat & ext4_incompat != 0 || ro_compat & ext4_ro != 0 {
            FsKind::Ext4
        } else if compat & 0x4 != 0 {
            FsKind::Ext3
        } else {
            FsKind::Ext2
        };
        return Some(FsProbe {
            kind,
            label: cstr(&head[1024 + 120..1024 + 136]),
            uuid: uuid_be(&head[1024 + 104..1024 + 120]),
        });
    }

    // swap: signature in the last 10 bytes of the first 4 KiB page.
    if head.len() >= 4096 && (&head[4086..4096] == b"SWAPSPACE2" || &head[4086..4096] == b"SWAP-SPACE")
    {
        return Some(FsProbe {
            kind: FsKind::Swap,
            label: cstr(&head[1052..1068]),
            uuid: uuid_be(&head[1036..1052]),
        });
    }

    // btrfs: superblock at 64 KiB.
    if let Some(sb) = read(65536, 4096)
        && sb.len() >= 299 + 256
        && &sb[64..72] == b"_BHRfS_M"
    {
        return Some(FsProbe {
            kind: FsKind::Btrfs,
            label: cstr(&sb[299..299 + 256]),
            uuid: uuid_be(&sb[32..48]),
        });
    }
    None
}

fn probe_fat(b: &[u8]) -> Option<FsProbe> {
    if b.len() < 512 || b[510] != 0x55 || b[511] != 0xAA {
        return None;
    }
    let bytes_per_sector = le16(b, 11);
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) || !(b[0] == 0xEB || b[0] == 0xE9) {
        return None;
    }
    let label_of = |raw: &[u8]| {
        let l = cstr(raw);
        if l == "NO NAME" { String::new() } else { l }
    };
    if &b[82..87] == b"FAT32" {
        return Some(FsProbe {
            kind: FsKind::Fat32,
            label: label_of(&b[71..82]),
            uuid: Some(format!("{:04X}-{:04X}", le32(b, 67) >> 16, le32(b, 67) & 0xffff)),
        });
    }
    if &b[54..57] == b"FAT" {
        let kind = if &b[54..59] == b"FAT12" {
            FsKind::Other("FAT12".into())
        } else {
            FsKind::Fat16
        };
        return Some(FsProbe {
            kind,
            label: label_of(&b[43..54]),
            uuid: Some(format!("{:04X}-{:04X}", le32(b, 39) >> 16, le32(b, 39) & 0xffff)),
        });
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Partition tables
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableEntry {
    pub first_lba: u64,
    pub sectors: u64,
    /// GPT type GUID (upper case) or MBR type as two hex digits.
    pub type_id: String,
    pub type_name: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub style: PartitionStyle,
    pub entries: Vec<TableEntry>,
}

fn guid_string(b: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{}",
        le32(b, 0),
        le16(b, 4),
        le16(b, 6),
        b[8],
        b[9],
        b[10..16].iter().map(|c| format!("{c:02X}")).collect::<String>()
    )
}

pub fn gpt_type_name(guid: &str) -> Option<&'static str> {
    Some(match guid {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI System",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Microsoft basic data",
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => "Windows recovery",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "A19D880F-05FC-4D3B-A006-743F0F84911E" => "Linux RAID",
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => "Linux LVM",
        "933AC7E1-2EB4-4F13-B844-0E14E2AEF915" => "Linux home",
        "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" => "Linux root (x86-64)",
        "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS",
        _ => return None,
    })
}

pub fn mbr_type_name(t: u8) -> Option<&'static str> {
    Some(match t {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0e => "FAT16",
        0x05 | 0x0f | 0x85 => "Extended",
        0x07 => "NTFS/exFAT",
        0x0b | 0x0c => "FAT32",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0x8e => "Linux LVM",
        0xee => "GPT protective",
        0xef => "EFI System",
        0xfd => "Linux RAID",
        _ => return None,
    })
}

/// Read the partition table, if there is one. `lss` is the logical sector size.
pub fn read_table(read: ReadAt<'_>, lss: u32) -> Option<Table> {
    let lss = u64::from(lss.max(512));
    let first = read(0, 512)?;
    if first.len() < 512 {
        return None;
    }
    let hdr = read(lss, 92)?;
    if hdr.len() >= 92 && &hdr[0..8] == b"EFI PART" {
        let entries_lba = le64(&hdr, 72);
        let count = le32(&hdr, 80) as u64;
        let size = le32(&hdr, 84) as u64;
        if (128..=4096).contains(&size) && count > 0 && count * size <= 1 << 20 {
            let raw = read(entries_lba.checked_mul(lss)?, (count * size) as usize)?;
            if (raw.len() as u64) < count * size {
                return None;
            }
            let mut entries = Vec::new();
            for i in 0..count as usize {
                let e = &raw[i * size as usize..(i + 1) * size as usize];
                if e[..16].iter().all(|&c| c == 0) {
                    continue;
                }
                let first_lba = le64(e, 32);
                let last_lba = le64(e, 40);
                let type_id = guid_string(&e[0..16]);
                let units: Vec<u16> = e[56..128.min(e.len())]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|&u| u != 0)
                    .collect();
                let name = String::from_utf16_lossy(&units);
                entries.push(TableEntry {
                    first_lba,
                    sectors: last_lba.saturating_sub(first_lba) + 1,
                    type_name: gpt_type_name(&type_id).map(Into::into),
                    type_id,
                    name: (!name.is_empty()).then_some(name),
                });
            }
            return Some(Table {
                style: PartitionStyle::Gpt,
                entries,
            });
        }
    }
    let status_ok = (0..4).all(|i| matches!(first[446 + i * 16], 0x00 | 0x80));
    if first[510] == 0x55 && first[511] == 0xAA && status_ok {
        let mut entries = Vec::new();
        for i in 0..4 {
            let e = &first[446 + i * 16..446 + (i + 1) * 16];
            let t = e[4];
            let sectors = u64::from(le32(e, 12));
            if t == 0 || sectors == 0 {
                continue;
            }
            entries.push(TableEntry {
                first_lba: u64::from(le32(e, 8)),
                sectors,
                type_id: format!("{t:02x}"),
                type_name: mbr_type_name(t).map(Into::into),
                name: None,
            });
        }
        return Some(Table {
            style: PartitionStyle::Mbr,
            entries,
        });
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An in-memory "device".
    pub(crate) struct Image(pub Vec<u8>);
    impl Image {
        pub fn new(len: usize) -> Self {
            Image(vec![0; len])
        }
        pub fn put(&mut self, off: usize, bytes: &[u8]) {
            self.0[off..off + bytes.len()].copy_from_slice(bytes);
        }
        pub fn reader(&self) -> impl Fn(u64, usize) -> Option<Vec<u8>> + '_ {
            move |off, len| {
                let off = off as usize;
                if off >= self.0.len() {
                    return None;
                }
                Some(self.0[off..(off + len).min(self.0.len())].to_vec())
            }
        }
    }

    fn ext(img: &mut Image, label: &str, compat: u32, incompat: u32, ro: u32) {
        img.put(1024 + 56, &0xEF53u16.to_le_bytes());
        img.put(1024 + 92, &compat.to_le_bytes());
        img.put(1024 + 96, &incompat.to_le_bytes());
        img.put(1024 + 100, &ro.to_le_bytes());
        img.put(1024 + 104, &[0x3f, 0x7d, 0xbb, 0xf0, 0x21, 0x42, 0x42, 0x9b, 0x86, 0x2c, 0xf2, 0x4f, 0x79, 0x61, 0xd1, 0x1f]);
        img.put(1024 + 120, label.as_bytes());
    }

    #[test]
    fn ext_variants() {
        let mut i = Image::new(1 << 20);
        ext(&mut i, "hi", 0x4, 0x2 | 0x40, 0x8);
        let p = probe_fs(&i.reader()).unwrap();
        assert_eq!(p.kind, FsKind::Ext4);
        assert_eq!(p.label, "hi");
        assert_eq!(p.uuid.as_deref(), Some("3f7dbbf0-2142-429b-862c-f24f7961d11f"));

        let mut i = Image::new(1 << 20);
        ext(&mut i, "", 0x4, 0x2, 0);
        assert_eq!(probe_fs(&i.reader()).unwrap().kind, FsKind::Ext3);
        let mut i = Image::new(1 << 20);
        ext(&mut i, "", 0, 0x2, 0);
        assert_eq!(probe_fs(&i.reader()).unwrap().kind, FsKind::Ext2);
    }

    #[test]
    fn xfs_btrfs_swap_fat_ntfs() {
        let mut i = Image::new(1 << 20);
        i.put(0, b"XFSB");
        i.put(108, b"xfsvol");
        let p = probe_fs(&i.reader()).unwrap();
        assert_eq!((p.kind, p.label.as_str()), (FsKind::Xfs, "xfsvol"));

        let mut i = Image::new(1 << 20);
        i.put(65536 + 64, b"_BHRfS_M");
        i.put(65536 + 299, b"pool");
        let p = probe_fs(&i.reader()).unwrap();
        assert_eq!((p.kind, p.label.as_str()), (FsKind::Btrfs, "pool"));

        let mut i = Image::new(1 << 20);
        i.put(4086, b"SWAPSPACE2");
        i.put(1052, b"swp");
        let p = probe_fs(&i.reader()).unwrap();
        assert_eq!((p.kind, p.label.as_str()), (FsKind::Swap, "swp"));

        let mut i = Image::new(1 << 20);
        i.put(0, &[0xEB, 0x58, 0x90]);
        i.put(11, &512u16.to_le_bytes());
        i.put(71, b"STICK      ");
        i.put(82, b"FAT32   ");
        i.put(510, &[0x55, 0xAA]);
        let p = probe_fs(&i.reader()).unwrap();
        assert_eq!((p.kind, p.label.as_str()), (FsKind::Fat32, "STICK"));

        let mut i = Image::new(1 << 20);
        i.put(3, b"NTFS    ");
        assert_eq!(probe_fs(&i.reader()).unwrap().kind, FsKind::Ntfs);
        let mut i = Image::new(1 << 20);
        i.put(3, b"EXFAT   ");
        assert_eq!(probe_fs(&i.reader()).unwrap().kind, FsKind::Exfat);
    }

    #[test]
    fn containers_win_over_stale_fs() {
        let mut i = Image::new(1 << 20);
        ext(&mut i, "old", 0, 0x2, 0);
        i.put(4096, &0xa92b_4efcu32.to_le_bytes());
        assert_eq!(probe_fs(&i.reader()).unwrap().kind, FsKind::MdMember);
        let mut i = Image::new(1 << 20);
        i.put(512, b"LABELONE");
        i.put(512 + 24, b"LVM2 001");
        assert_eq!(probe_fs(&i.reader()).unwrap().kind, FsKind::LvmPv);
        assert!(probe_fs(&Image::new(1 << 20).reader()).is_none());
    }

    #[test]
    fn gpt_table() {
        let mut i = Image::new(1 << 20);
        i.put(512, b"EFI PART");
        i.put(512 + 72, &2u64.to_le_bytes());
        i.put(512 + 80, &128u32.to_le_bytes());
        i.put(512 + 84, &128u32.to_le_bytes());
        // entry 0: Linux filesystem GUID 0FC63DAF-8483-4772-8E79-3D69D8477DE4 mixed endian
        let guid = [0xAF, 0x3D, 0xC6, 0x0F, 0x83, 0x84, 0x72, 0x47, 0x8E, 0x79, 0x3D, 0x69, 0xD8, 0x47, 0x7D, 0xE4];
        i.put(1024, &guid);
        i.put(1024 + 16, &[1; 16]);
        i.put(1024 + 32, &2048u64.to_le_bytes());
        i.put(1024 + 40, &22527u64.to_le_bytes());
        let name: Vec<u8> = "root".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        i.put(1024 + 56, &name);
        let t = read_table(&i.reader(), 512).unwrap();
        assert_eq!(t.style, PartitionStyle::Gpt);
        assert_eq!(t.entries.len(), 1);
        let e = &t.entries[0];
        assert_eq!(e.type_id, "0FC63DAF-8483-4772-8E79-3D69D8477DE4");
        assert_eq!(e.type_name.as_deref(), Some("Linux filesystem"));
        assert_eq!(e.name.as_deref(), Some("root"));
        assert_eq!((e.first_lba, e.sectors), (2048, 20480));
    }

    #[test]
    fn mbr_table_and_blank() {
        let mut i = Image::new(1 << 20);
        i.put(446 + 4, &[0x83]);
        i.put(446 + 8, &2048u32.to_le_bytes());
        i.put(446 + 12, &4096u32.to_le_bytes());
        i.put(510, &[0x55, 0xAA]);
        let t = read_table(&i.reader(), 512).unwrap();
        assert_eq!(t.style, PartitionStyle::Mbr);
        assert_eq!(t.entries[0].type_name.as_deref(), Some("Linux"));
        assert!(read_table(&Image::new(1 << 20).reader(), 512).is_none());
        // A boot signature with no entries is an empty MBR (what `sfdisk` writes for `label: dos`).
        let mut e = Image::new(1 << 20);
        e.put(510, &[0x55, 0xAA]);
        let t = read_table(&e.reader(), 512).unwrap();
        assert_eq!((t.style, t.entries.len()), (PartitionStyle::Mbr, 0));
        // Garbage in a status byte is not an MBR.
        e.put(446, &[0x42]);
        assert!(read_table(&e.reader(), 512).is_none());
    }
}
