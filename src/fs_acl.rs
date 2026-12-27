//! POSIX ACLs as ext4 and F2FS store them (version 1, short entries for the
//! owner, group, mask and other and full ones with an id for named users and
//! groups) and as Linux shows them in `system.posix_acl_*` (version 2, every
//! entry with an id, `u32::MAX` where there is none).

use crate::disk::{le16, le32};
use crate::fs_core::{FsError, Result};

pub(crate) const ACL_USER_OBJ: u16 = 1;
pub(crate) const ACL_USER: u16 = 2;
pub(crate) const ACL_GROUP_OBJ: u16 = 4;
pub(crate) const ACL_GROUP: u16 = 8;
pub(crate) const ACL_MASK: u16 = 0x10;
pub(crate) const ACL_OTHER: u16 = 0x20;

/// The Linux xattr value from the stored one.
pub fn to_xattr(v: &[u8]) -> Result<Vec<u8>> {
    let bad = || FsError::Corrupt("bad ACL".into());
    if v.len() < 4 || le32(v, 0) != 1 {
        return Err(bad());
    }
    let mut out = Vec::new();
    out.extend_from_slice(&2u32.to_le_bytes());
    let mut at = 4;
    while at < v.len() {
        if at + 4 > v.len() {
            return Err(bad());
        }
        let tag = le16(v, at);
        let perm = le16(v, at + 2);
        let (id, len) = match tag {
            ACL_USER | ACL_GROUP => {
                if at + 8 > v.len() {
                    return Err(bad());
                }
                (le32(v, at + 4), 8)
            }
            ACL_USER_OBJ | ACL_GROUP_OBJ | ACL_MASK | ACL_OTHER => (u32::MAX, 4),
            _ => return Err(bad()),
        };
        if perm & !7 != 0 {
            return Err(bad());
        }
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
        at += len;
    }
    Ok(out)
}

/// The stored value from a Linux xattr one; malformed input is refused.
pub fn from_xattr(v: &[u8]) -> Result<Vec<u8>> {
    let entries = parse_acl_v2(v)?;
    let mut out = Vec::new();
    out.extend_from_slice(&1u32.to_le_bytes());
    for (tag, perm, id) in entries {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&perm.to_le_bytes());
        if matches!(tag, ACL_USER | ACL_GROUP) {
            out.extend_from_slice(&id.to_le_bytes());
        }
    }
    Ok(out)
}

/// The entries `(tag, permissions, id)` of a POSIX ACL in the Linux xattr
/// format (version 2); a malformed value is refused.
pub(crate) fn parse_acl_v2(v: &[u8]) -> Result<Vec<(u16, u16, u32)>> {
    let bad = || FsError::WriteRefused("malformed POSIX ACL value".into());
    if v.len() < 4 || !(v.len() - 4).is_multiple_of(8) || le32(v, 0) != 2 {
        return Err(bad());
    }
    let entries: Vec<(u16, u16, u32)> = v[4..]
        .chunks_exact(8)
        .map(|e| {
            let (tag, perm, id) = (le16(e, 0), le16(e, 2), le32(e, 4));
            // USER_OBJ, USER, GROUP_OBJ, GROUP, MASK and OTHER.
            if !matches!(tag, 1 | ACL_USER | 4 | ACL_GROUP | 0x10 | 0x20) || perm & !7 != 0 {
                return Err(bad());
            }
            Ok((tag, perm, id))
        })
        .collect::<Result<_>>()?;
    // a list with entries has the owner, the group and the others once each
    let count = |t: u16| entries.iter().filter(|e| e.0 == t).count();
    if !entries.is_empty() && (count(1) != 1 || count(4) != 1 || count(0x20) != 1 || count(0x10) > 1) {
        return Err(bad());
    }
    Ok(entries)
}

/// What setting the access ACL `v` (Linux xattr format) does to a file whose
/// permission bits are `mode`, as `posix_acl_update_mode` does in the kernel:
/// the owner, group (or mask, when there is one) and other bits follow the
/// ACL, and an ACL that adds nothing to the mode (no named entries, no mask)
/// is not kept. Returns the new permission bits and whether to store the ACL.
pub fn equiv_mode(v: &[u8], mode: u32) -> Result<(u32, bool)> {
    let (mut m, mut group_obj, mut mask, mut extended) = (0u32, 0u32, None, false);
    let entries = parse_acl_v2(v)?;
    // an empty list removes the ACL and leaves the mode alone
    if entries.is_empty() {
        return Ok((mode, false));
    }
    for (tag, perm, _) in entries {
        let perm = u32::from(perm);
        match tag {
            1 => m |= perm << 6,
            4 => group_obj = perm,
            0x20 => m |= perm,
            0x10 => mask = Some(perm),
            _ => extended = true,
        }
    }
    // The mask decides the group bits wherever it is in the list.
    extended |= mask.is_some();
    m |= mask.unwrap_or(group_obj) << 3;
    Ok(((mode & !0o777) | m, extended))
}

/// What `posix_acl_update_mode` makes of setting an attribute.
pub struct AclStep {
    /// New permission bits (setuid, setgid and sticky kept), when they change.
    pub mode: Option<u32>,
    /// False when the ACL adds nothing to the mode and must not be stored.
    pub store: bool,
}

/// The effect of `set_attribute(name, value)` on the mode of a file whose
/// full mode is `mode`: only an access ACL has one.
pub fn access_step(name: &str, value: Option<&[u8]>, mode: u32) -> Result<AclStep> {
    match (name, value) {
        ("system.posix_acl_access", Some(v)) => {
            let (bits, extended) = equiv_mode(v, mode & 0o777)?;
            let new = (mode & 0o7000) | bits;
            Ok(AclStep {
                mode: (new != mode & 0o7777).then_some(new),
                store: extended,
            })
        }
        _ => Ok(AclStep {
            mode: None,
            store: true,
        }),
    }
}

/// The two changes [`set_attribute_with_acl`] makes in an engine.
pub(crate) trait AclSink {
    fn chmod(&mut self, path: &str, mode: u16) -> Result<()>;
    /// Writes or removes the attribute itself.
    fn store(&mut self, path: &str, name: &str, value: Option<&[u8]>) -> Result<()>;
}

/// Sets (or, with no value, removes) the attribute `name` of `path` in `fs`,
/// whose mode is `mode`: an access ACL changes the mode, and one that only
/// repeats it is not kept (and drops an old one).
pub(crate) fn set_attribute_with_acl(
    fs: &mut impl AclSink,
    path: &str,
    name: &str,
    value: Option<&[u8]>,
    mode: u32,
) -> Result<()> {
    let step = access_step(name, value, mode)?;
    if let Some(m) = step.mode {
        fs.chmod(path, m as u16)?;
    }
    if !step.store {
        return match fs.store(path, name, None) {
            Err(FsError::NotFound(_)) => Ok(()),
            r => r,
        };
    }
    fs.store(path, name, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut x = 2u32.to_le_bytes().to_vec();
        for (t, p, i) in [(1u16, 6u16, u32::MAX), (2, 4, 1000), (4, 4, u32::MAX), (8, 5, 50), (0x10, 4, u32::MAX), (0x20, 0, u32::MAX)] {
            x.extend_from_slice(&t.to_le_bytes());
            x.extend_from_slice(&p.to_le_bytes());
            x.extend_from_slice(&i.to_le_bytes());
        }
        let d = from_xattr(&x).unwrap();
        // 4 header + 4 short entries of 4 + 2 full of 8
        assert_eq!(d.len(), 4 + 4 * 4 + 2 * 8);
        assert_eq!(to_xattr(&d).unwrap(), x);
        assert!(from_xattr(b"junk").is_err());
        // mask::r-- gives the group bits r--
        assert_eq!(equiv_mode(&x, 0o644).unwrap(), (0o640, true));
        // user::rwx group::r-x other::r-x is only the mode
        let mut t = 2u32.to_le_bytes().to_vec();
        for (tag, perm) in [(1u16, 7u16), (4, 5), (0x20, 5)] {
            t.extend_from_slice(&tag.to_le_bytes());
            t.extend_from_slice(&perm.to_le_bytes());
            t.extend_from_slice(&u32::MAX.to_le_bytes());
        }
        assert_eq!(equiv_mode(&t, 0o4600).unwrap(), (0o4755, false));
        assert!(equiv_mode(b"junk", 0o600).is_err());
    }
}
