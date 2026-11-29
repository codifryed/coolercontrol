// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a SATA drive says of itself. The SCSI layer cuts a drive's model to 16 characters and
//! its firmware revision to 4, but keeps the drive's whole ATA IDENTIFY answer in VPD page 0x89.
//! The kernel caches that page when it scans the drive, so reading it wakes no disk.

use crate::repositories::hwmon::devices;
use crate::repositories::hwmon::identity::{IdentityReader, Stalled};
use std::fmt;
use std::ops::{Not, Range};
use std::path::Path;

const VPD_PAGE_ATA_INFORMATION: u8 = 0x89;
/// Where the page states the command that the IDENTIFY data answers.
const COMMAND_CODE_OFFSET: usize = 56;
const COMMAND_IDENTIFY_DEVICE: u8 = 0xEC;
/// Where the 512 bytes of IDENTIFY data begin.
const IDENTIFY_OFFSET: usize = 60;
// IDENTIFY words are 2 bytes each: the firmware revision is words 23 to 26, and the model
// words 27 to 46. The serial number beside them is left unread.
const FIRMWARE_REVISION: Range<usize> = 46..54;
const MODEL: Range<usize> = 54..94;
/// The page must reach the end of the model, the last field read.
const PAGE_LEN_MIN: usize = IDENTIFY_OFFSET + MODEL.end;

// The words below lie past the model, and a page cut short of one leaves its fact out.
/// The sector count of a drive without 48-bit addresses, in words 60 and 61.
const WORD_SECTORS_28_BIT: usize = 60;
/// The speed the SATA link runs at, in bits 3:1.
const WORD_SATA_CURRENT: usize = 77;
/// Bit 10 set for a drive with 48-bit addresses. Valid with bit 14 set and 15 clear.
const WORD_COMMAND_SETS: usize = 83;
/// The sector count in words 100 to 103, lowest word first. Reserved without 48-bit addresses.
const WORD_SECTORS_48_BIT: usize = 100;
/// Bit 12 set for a logical sector that is not 512 bytes. Valid with bit 14 set and 15 clear.
const WORD_SECTOR_SIZE_INFO: usize = 106;
/// The logical sector size in words, in words 117 and 118.
const WORD_LOGICAL_SECTOR_WORDS: usize = 117;
/// The form factor in bits 3:0.
const WORD_FORM_FACTOR: usize = 168;
const WORD_ROTATION_RATE: usize = 217;
const SECTOR_BYTES_DEFAULT: u64 = 512;
const ROTATION_NON_ROTATING: u16 = 0x0001;
/// The values that are a rate in RPM. Lower ones and `0xFFFF` are reserved.
const ROTATION_RPM_RANGE: Range<u16> = 0x0401..0xFFFF;

const _: () = assert!(FIRMWARE_REVISION.end == MODEL.start);
const _: () = assert!(WORD_SECTORS_28_BIT * 2 >= MODEL.end);

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AtaIdentity {
    pub model: Option<String>,
    pub firmware_revision: Option<String>,
    pub capacity_bytes: Option<u64>,
    pub rotation_rate: Option<RotationRate>,
    pub form_factor: Option<&'static str>,
    /// The link the drive is on, as `SATA 6.0 Gb/s`.
    pub interface: Option<&'static str>,
}

/// How fast the drive's platters turn, or that it has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RotationRate {
    SolidState,
    Rpm(u16),
}

impl fmt::Display for RotationRate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SolidState => write!(formatter, "Solid State"),
            Self::Rpm(rpm) => write!(formatter, "{rpm} RPM"),
        }
    }
}

impl AtaIdentity {
    /// Whether the drive's SCSI model bears this identity out. The kernel makes the SCSI model
    /// of the first 16 characters of the ATA one, and a USB bridge may split the ATA model into
    /// the SCSI vendor and model, which leaves the SCSI model as a later part of it. A page whose
    /// model holds the SCSI one nowhere was filled some other way, as in another byte order, and
    /// reads as plausible garbage.
    pub fn is_confirmed_by(&self, scsi_model: &str) -> bool {
        let scsi_model = scsi_model.trim();
        if scsi_model.is_empty() {
            return false;
        }
        self.model
            .as_deref()
            .is_some_and(|model| model.contains(scsi_model))
    }
}

/// Reads the drive's ATA identity. `Ok(None)` for a device that is not a SATA drive.
///
/// # Errors
///
/// `Stalled` when the read got no answer.
pub async fn read(
    base_path: &Path,
    reader: &IdentityReader,
) -> Result<Option<AtaIdentity>, Stalled> {
    let page_path = devices::device_path(base_path).join("vpd_pg89");
    let page = reader.bytes(&page_path).await?;
    Ok(page.and_then(|page| parse(&page)))
}

/// Split out from the read so the byte handling is testable.
fn parse(page: &[u8]) -> Option<AtaIdentity> {
    if page.len() < PAGE_LEN_MIN {
        return None;
    }
    if page[1] != VPD_PAGE_ATA_INFORMATION {
        return None;
    }
    // An ATAPI device answers IDENTIFY PACKET DEVICE instead, and is no drive of ours.
    if page[COMMAND_CODE_OFFSET] != COMMAND_IDENTIFY_DEVICE {
        return None;
    }
    let identify_data = &page[IDENTIFY_OFFSET..];
    let identity = AtaIdentity {
        model: ata_string(&identify_data[MODEL]),
        firmware_revision: ata_string(&identify_data[FIRMWARE_REVISION]),
        capacity_bytes: capacity_bytes(identify_data),
        rotation_rate: rotation_rate(identify_data),
        form_factor: form_factor(identify_data),
        interface: interface(identify_data),
    };
    if identity == AtaIdentity::default() {
        return None;
    }
    Some(identity)
}

/// An ATA string holds its characters two to a word with the first in the high byte, so on the
/// wire each pair arrives swapped. Padded with spaces. Anything but printable ASCII means the
/// field is not what it should be, and is left out.
fn ata_string(field: &[u8]) -> Option<String> {
    let (pairs, odd_byte) = field.as_chunks::<2>();
    assert_eq!(odd_byte, [0_u8; 0]);
    let mut text = String::with_capacity(field.len());
    for pair in pairs {
        for byte in [pair[1], pair[0]] {
            let is_printable = byte == b' ' || byte.is_ascii_graphic();
            if is_printable {
                text.push(char::from(byte));
            } else if byte != 0 {
                return None;
            }
        }
    }
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.to_owned())
}

/// One IDENTIFY word, which the page holds low byte first. None past the end of the data.
fn word(identify_data: &[u8], index: usize) -> Option<u16> {
    let bytes = identify_data.get(index * 2..index * 2 + 2)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Two words as one number, the lower word first.
fn double_word(identify_data: &[u8], index: usize) -> Option<u32> {
    let low = word(identify_data, index)?;
    let high = word(identify_data, index + 1)?;
    Some(u32::from(high) << 16 | u32::from(low))
}

/// The drive's size: its sector count times its logical sector size. A drive too old for 48-bit
/// addresses states its size in the 28-bit count, and what its 48-bit words hold means nothing.
fn capacity_bytes(identify_data: &[u8]) -> Option<u64> {
    let command_sets = word(identify_data, WORD_COMMAND_SETS)?;
    let has_48_bit_addresses = command_sets & 0xC400 == 0x4400;
    let mut sectors = 0;
    if has_48_bit_addresses {
        let sectors_low = double_word(identify_data, WORD_SECTORS_48_BIT)?;
        let sectors_high = double_word(identify_data, WORD_SECTORS_48_BIT + 2)?;
        sectors = u64::from(sectors_high) << 32 | u64::from(sectors_low);
    }
    if sectors == 0 {
        sectors = u64::from(double_word(identify_data, WORD_SECTORS_28_BIT)?);
    }
    if sectors == 0 {
        return None;
    }
    sectors.checked_mul(sector_bytes(identify_data)?)
}

/// The logical sector size in bytes: 512 unless the drive states another.
fn sector_bytes(identify_data: &[u8]) -> Option<u64> {
    let size_info = word(identify_data, WORD_SECTOR_SIZE_INFO)?;
    let is_valid = size_info & 0xC000 == 0x4000;
    if is_valid.not() {
        return Some(SECTOR_BYTES_DEFAULT);
    }
    let is_stated = size_info & 0x1000 != 0;
    if is_stated.not() {
        return Some(SECTOR_BYTES_DEFAULT);
    }
    let sector_words = double_word(identify_data, WORD_LOGICAL_SECTOR_WORDS)?;
    if sector_words == 0 {
        return None;
    }
    Some(u64::from(sector_words) * 2)
}

fn rotation_rate(identify_data: &[u8]) -> Option<RotationRate> {
    let rate = word(identify_data, WORD_ROTATION_RATE)?;
    if rate == ROTATION_NON_ROTATING {
        return Some(RotationRate::SolidState);
    }
    ROTATION_RPM_RANGE
        .contains(&rate)
        .then_some(RotationRate::Rpm(rate))
}

/// The nominal form factor. None for a drive that does not report one, and for a code the
/// standard has not defined.
fn form_factor(identify_data: &[u8]) -> Option<&'static str> {
    match word(identify_data, WORD_FORM_FACTOR)? & 0x000F {
        1 => Some("5.25 inch"),
        2 => Some("3.5 inch"),
        3 => Some("2.5 inch"),
        4 => Some("1.8 inch"),
        5 => Some("Less than 1.8 inch"),
        6 => Some("mSATA"),
        7 => Some("M.2"),
        8 => Some("MicroSSD"),
        9 => Some("CFast"),
        _ => None,
    }
}

/// The speed the SATA link was negotiated at. A drive that does not report it leaves the word
/// zero, or all ones.
fn interface(identify_data: &[u8]) -> Option<&'static str> {
    let current = word(identify_data, WORD_SATA_CURRENT)?;
    if current == 0xFFFF {
        return None;
    }
    match (current >> 1) & 0x0007 {
        1 => Some("SATA 1.5 Gb/s"),
        2 => Some("SATA 3.0 Gb/s"),
        3 => Some("SATA 6.0 Gb/s"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs;

    /// The length of a whole page: its header and 512 bytes of IDENTIFY data.
    const WHOLE_PAGE_LEN: usize = 572;

    /// The real page, as long as a whole one, with nothing in the part that was not kept.
    fn whole_page() -> Vec<u8> {
        let mut page = INTEL_320_PAGE.to_vec();
        page.resize(WHOLE_PAGE_LEN, 0);
        page
    }

    fn set_word(page: &mut [u8], index: usize, value: u16) {
        let offset = IDENTIFY_OFFSET + index * 2;
        page[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    /// The start of the page an Intel 320 Series drive gives, as read from a real system. The
    /// page is 572 bytes long, and nothing past these is read.
    const INTEL_320_PAGE: [u8; 192] = [
        0x00, 0x89, 0x02, 0x38, 0x00, 0x00, 0x00, 0x00, 0x6c, 0x69, 0x6e, 0x75, 0x78, 0x20, 0x20,
        0x20, 0x6c, 0x69, 0x62, 0x61, 0x74, 0x61, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20,
        0x20, 0x20, 0x33, 0x2e, 0x30, 0x30, 0x34, 0x80, 0x40, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xec, 0x00, 0x00, 0x00,
        0x40, 0x00, 0xff, 0x3f, 0x37, 0xc8, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x56, 0x43, 0x52, 0x50, 0x34, 0x31, 0x31, 0x37, 0x31, 0x30,
        0x4b, 0x57, 0x36, 0x31, 0x44, 0x30, 0x4e, 0x47, 0x20, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x50, 0x34, 0x31, 0x43, 0x45, 0x4c, 0x34, 0x30, 0x4e, 0x49, 0x45, 0x54, 0x20, 0x4c,
        0x53, 0x53, 0x53, 0x44, 0x32, 0x41, 0x57, 0x42, 0x36, 0x31, 0x47, 0x30, 0x4c, 0x33, 0x20,
        0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20, 0x20,
        0x20, 0x20, 0x20, 0x20, 0x10, 0x80, 0x00, 0x00, 0x00, 0x2f, 0x00, 0x40, 0x00, 0x00, 0x00,
        0x00, 0x07, 0x00, 0xf0, 0xff, 0x01, 0x00, 0x3f, 0x00, 0x10, 0xfc, 0x3e, 0x00, 0x01, 0x01,
        0xff, 0xff, 0xff, 0x0f, 0x00, 0x00, 0x07, 0x00, 0x03, 0x00, 0x78, 0x00,
    ];

    /// Goal: the whole model and firmware revision come out of a real drive's page, where SCSI
    /// shows only `INTEL SSDSA2BW16` and `4PC1`.
    /// Method: parse the page as it was read.
    #[test]
    fn a_real_page_gives_the_whole_model() {
        let identity = parse(&INTEL_320_PAGE).unwrap();
        assert_eq!(identity.model.as_deref(), Some("INTEL SSDSA2BW160G3L"));
        assert_eq!(identity.firmware_revision.as_deref(), Some("4PC1LE04"));
    }

    /// Goal: a drive states its size, rotation rate, form factor and link speed.
    /// Method: the words a 2 TB 5400 RPM laptop drive reports, then a solid state drive with
    /// 4096 byte sectors, then a drive too old for a 48-bit sector count.
    #[test]
    fn a_whole_page_gives_the_drive_facts() {
        let mut page = whole_page();
        set_word(&mut page, WORD_SATA_CURRENT, 0x0006);
        set_word(&mut page, WORD_COMMAND_SETS, 0x4400);
        // 3 907 029 168 sectors.
        set_word(&mut page, WORD_SECTORS_48_BIT, 0x88B0);
        set_word(&mut page, WORD_SECTORS_48_BIT + 1, 0xE8E0);
        // 4096 byte physical sectors over 512 byte logical ones.
        set_word(&mut page, WORD_SECTOR_SIZE_INFO, 0x6003);
        set_word(&mut page, WORD_FORM_FACTOR, 0x0003);
        set_word(&mut page, WORD_ROTATION_RATE, 5400);
        let identity = parse(&page).unwrap();
        assert_eq!(identity.capacity_bytes, Some(2_000_398_934_016));
        assert_eq!(identity.rotation_rate, Some(RotationRate::Rpm(5400)));
        assert_eq!(identity.form_factor, Some("2.5 inch"));
        assert_eq!(identity.interface, Some("SATA 6.0 Gb/s"));

        set_word(&mut page, WORD_SECTOR_SIZE_INFO, 0x5000);
        set_word(&mut page, WORD_LOGICAL_SECTOR_WORDS, 2048);
        set_word(&mut page, WORD_ROTATION_RATE, ROTATION_NON_ROTATING);
        let identity = parse(&page).unwrap();
        assert_eq!(identity.capacity_bytes, Some(3_907_029_168 * 4096));
        assert_eq!(identity.rotation_rate, Some(RotationRate::SolidState));

        let mut old_page = whole_page();
        set_word(&mut old_page, WORD_SECTORS_28_BIT, 0x2000);
        set_word(&mut old_page, WORD_SECTORS_28_BIT + 1, 0x0001);
        let identity = parse(&old_page).unwrap();
        assert_eq!(identity.capacity_bytes, Some(0x0001_2000 * 512));
    }

    /// Goal: the 48-bit sector count is believed only from a drive that says it has 48-bit
    /// addresses, and any other drive's size is its 28-bit count.
    /// Method: both counts set, under a word 83 without the bit, then one whose validity bits
    /// are wrong each way, then the valid one.
    #[test]
    fn the_48_bit_count_needs_48_bit_addresses() {
        let mut page = whole_page();
        set_word(&mut page, WORD_SECTORS_28_BIT, 0x2000);
        set_word(&mut page, WORD_SECTORS_28_BIT + 1, 0x0001);
        set_word(&mut page, WORD_SECTORS_48_BIT, 0x88B0);
        set_word(&mut page, WORD_SECTORS_48_BIT + 1, 0xE8E0);
        for command_sets in [0x0000, 0x4000, 0x0400, 0xC400, 0xFFFF] {
            set_word(&mut page, WORD_COMMAND_SETS, command_sets);
            let identity = parse(&page).unwrap();
            assert_eq!(
                identity.capacity_bytes,
                Some(0x0001_2000 * 512),
                "word 83 of {command_sets:#06x}"
            );
        }

        set_word(&mut page, WORD_COMMAND_SETS, 0x4400);
        let identity = parse(&page).unwrap();
        assert_eq!(identity.capacity_bytes, Some(2_000_398_934_016));
    }

    /// Goal: a fact the drive does not report is left out, and never guessed.
    /// Method: the real page cut where it was kept, a whole page of unset words, then words
    /// holding reserved values.
    #[test]
    fn unreported_drive_facts_are_left_out() {
        let cut_short = parse(&INTEL_320_PAGE).unwrap();
        assert_eq!(cut_short.capacity_bytes, None);
        assert_eq!(cut_short.rotation_rate, None);
        assert_eq!(cut_short.form_factor, None);
        assert_eq!(cut_short.interface, None);

        let mut page = whole_page();
        set_word(&mut page, WORD_SECTORS_28_BIT, 0);
        set_word(&mut page, WORD_SECTORS_28_BIT + 1, 0);
        let unset = parse(&page).unwrap();
        assert_eq!(unset.capacity_bytes, None);
        assert_eq!(unset.rotation_rate, None);
        assert_eq!(unset.form_factor, None);
        assert_eq!(unset.interface, None);

        set_word(&mut page, WORD_SATA_CURRENT, 0xFFFF);
        set_word(&mut page, WORD_FORM_FACTOR, 0x000F);
        set_word(&mut page, WORD_ROTATION_RATE, 0xFFFF);
        // A stated sector size of zero.
        set_word(&mut page, WORD_COMMAND_SETS, 0x4400);
        set_word(&mut page, WORD_SECTORS_48_BIT, 1);
        set_word(&mut page, WORD_SECTOR_SIZE_INFO, 0x5000);
        let reserved = parse(&page).unwrap();
        assert_eq!(reserved.capacity_bytes, None);
        assert_eq!(reserved.rotation_rate, None);
        assert_eq!(reserved.form_factor, None);
        assert_eq!(reserved.interface, None);
        assert_eq!(RotationRate::Rpm(7200).to_string(), "7200 RPM");
        assert_eq!(RotationRate::SolidState.to_string(), "Solid State");
    }

    /// Goal: a page that is not a drive's IDENTIFY answer gives nothing, and never a guess.
    /// Method: the real page, cut short, under another page code, and as an ATAPI answer.
    #[test]
    fn other_pages_give_nothing() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&INTEL_320_PAGE[..PAGE_LEN_MIN - 1]), None);
        assert!(parse(&INTEL_320_PAGE[..PAGE_LEN_MIN]).is_some());

        let mut unit_serial_page = INTEL_320_PAGE;
        unit_serial_page[1] = 0x80;
        assert_eq!(parse(&unit_serial_page), None);

        let mut atapi_page = INTEL_320_PAGE;
        atapi_page[COMMAND_CODE_OFFSET] = 0xA1;
        assert_eq!(parse(&atapi_page), None);

        let mut blank_page = INTEL_320_PAGE;
        blank_page[IDENTIFY_OFFSET..].fill(0);
        assert_eq!(parse(&blank_page), None);
    }

    /// Goal: a field holding anything but printable ASCII is left out, and the others are kept.
    /// Method: a control byte and a high byte in the model, with NUL and space padding accepted.
    #[test]
    fn a_field_that_is_not_text_is_left_out() {
        assert_eq!(ata_string(b"BA  ").as_deref(), Some("AB"));
        assert_eq!(ata_string(&[b'B', b'A', 0, 0]).as_deref(), Some("AB"));
        assert_eq!(ata_string(b"    "), None);
        assert_eq!(ata_string(&[0, 0]), None);
        assert_eq!(ata_string(&[b'B', 0x07]), None);
        assert_eq!(ata_string(&[0xff, b'A']), None);

        let mut page = INTEL_320_PAGE;
        page[IDENTIFY_OFFSET + MODEL.start] = 0x07;
        let identity = parse(&page).unwrap();
        assert_eq!(identity.model, None);
        assert_eq!(identity.firmware_revision.as_deref(), Some("4PC1LE04"));
    }

    /// Goal: an identity is believed only when its model holds the SCSI model, which the kernel
    /// cuts to 16 characters and a USB bridge may strip the vendor from.
    /// Method: the real drive's two models, the model as a bridge would give it, then a model
    /// in the other byte order, a blank SCSI model, and an identity without a model.
    #[test]
    fn only_the_scsi_model_confirms_an_identity() {
        let identity = parse(&INTEL_320_PAGE).unwrap();
        assert!(identity.is_confirmed_by("INTEL SSDSA2BW16"));
        assert!(identity.is_confirmed_by("INTEL SSDSA2BW16  \n"));
        assert!(identity.is_confirmed_by("SSDSA2BW160G3L"));
        assert!(identity.is_confirmed_by("NIET LSSSD2AWB61").not());
        assert!(identity.is_confirmed_by("").not());
        assert!(identity.is_confirmed_by("  \n").not());

        let without_model = AtaIdentity {
            firmware_revision: Some("4PC1LE04".to_owned()),
            ..Default::default()
        };
        assert!(without_model.is_confirmed_by("INTEL SSDSA2BW16").not());
    }

    /// Goal: the page is read from the drive's device directory, and a device without one is
    /// simply not a SATA drive.
    /// Method: an hwmon directory whose `device` holds the page, then one that holds nothing.
    #[test]
    fn the_page_is_read_from_the_device() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let device = tmp.path().join("device");
            cc_fs::create_dir_all(&device).await.unwrap();
            let reader = IdentityReader::inline();

            assert_eq!(read(tmp.path(), &reader).await, Ok(None));

            cc_fs::write(device.join("vpd_pg89"), INTEL_320_PAGE.to_vec())
                .await
                .unwrap();
            let identity = read(tmp.path(), &reader).await.unwrap().unwrap();
            assert_eq!(identity.model.as_deref(), Some("INTEL SSDSA2BW160G3L"));
        });
    }
}
