//! Decoding raw inotify records into backend-independent events.
//!
//! Names are kept as raw bytes: Linux filenames are not necessarily UTF-8 and
//! must never be lossily converted here.

use rustix::fs::inotify::{self, ReadFlags};

/// What happened, independent of the inotify mask representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// An entry was created in the watched directory.
    Create,
    /// An entry was deleted from the watched directory.
    Delete,
    /// A watched object's contents changed.
    Modify,
    /// Metadata or identity of a watched object changed.
    Attrib,
    /// A file opened for writing was closed.
    CloseWrite,
    /// An entry was moved away; `cookie` links it to the matching `MovedTo`.
    MovedFrom { cookie: u32 },
    /// An entry was moved in; `cookie` links it to the matching `MovedFrom`.
    MovedTo { cookie: u32 },
    /// The watched object itself was deleted.
    DeleteSelf,
    /// The watched object itself was moved; the watch follows the inode.
    MoveSelf,
    /// The backing filesystem was unmounted.
    Unmount,
    /// The inotify queue overflowed; events were lost and reconciliation is required.
    QueueOverflow,
    /// The watch was removed and no further events for it will arrive.
    Ignored,
    /// A mask bit without a dedicated variant, kept verbatim.
    Other { mask: u32 },
}

/// A decoded inotify event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedEvent {
    /// Watch descriptor the event was delivered for (`-1` for queue overflow).
    pub wd: i32,
    /// Decoded event kind.
    pub kind: EventKind,
    /// Entry name relative to the watched directory, as raw bytes.
    ///
    /// `None` for events about the watched object itself and for queue
    /// overflow.
    pub name: Option<Vec<u8>>,
}

impl DecodedEvent {
    /// Returns whether the kernel will emit no further events for this watch.
    ///
    /// `MoveSelf` is deliberately excluded: the watch follows the moved
    /// directory and stays valid under a new path.
    pub fn ends_watch(&self) -> bool {
        matches!(
            self.kind,
            EventKind::Ignored | EventKind::DeleteSelf | EventKind::Unmount
        )
    }
}

/// Raw event fields, decoupled from the borrowed rustix event type so masks
/// can be constructed synthetically in tests.
#[derive(Debug, Clone, Copy)]
pub struct RawEvent<'a> {
    /// Watch descriptor.
    pub wd: i32,
    /// Raw inotify mask.
    pub mask: ReadFlags,
    /// Rename cookie (zero when not applicable).
    pub cookie: u32,
    /// Entry name without the trailing NUL, as raw bytes.
    pub name: Option<&'a [u8]>,
}

impl<'a> RawEvent<'a> {
    /// Copies the fields of a rustix inotify event.
    pub fn from_rustix(event: &'a inotify::Event<'_>) -> Self {
        Self {
            wd: event.wd(),
            mask: event.events(),
            cookie: event.cookie(),
            name: event.file_name().map(|name| name.to_bytes()),
        }
    }
}

/// Decodes one raw record into a [`DecodedEvent`].
///
/// A record normally carries a single kind, but the mask is a bit set, so a
/// documented precedence picks the most significant bit when several are
/// present: overflow, unmount, ignored, self-delete, self-move, moved-from,
/// moved-to, create, delete, close-write, modify, attrib, otherwise `Other`.
///
/// `IN_Q_OVERFLOW` always has `wd == -1` and no name, so those fields are
/// normalized here even if a synthetic event carries different values.
pub fn decode(raw: RawEvent<'_>) -> DecodedEvent {
    let mask = raw.mask;
    let kind = if mask.contains(ReadFlags::QUEUE_OVERFLOW) {
        EventKind::QueueOverflow
    } else if mask.contains(ReadFlags::UNMOUNT) {
        EventKind::Unmount
    } else if mask.contains(ReadFlags::IGNORED) {
        EventKind::Ignored
    } else if mask.contains(ReadFlags::DELETE_SELF) {
        EventKind::DeleteSelf
    } else if mask.contains(ReadFlags::MOVE_SELF) {
        EventKind::MoveSelf
    } else if mask.contains(ReadFlags::MOVED_FROM) {
        EventKind::MovedFrom { cookie: raw.cookie }
    } else if mask.contains(ReadFlags::MOVED_TO) {
        EventKind::MovedTo { cookie: raw.cookie }
    } else if mask.contains(ReadFlags::CREATE) {
        EventKind::Create
    } else if mask.contains(ReadFlags::DELETE) {
        EventKind::Delete
    } else if mask.contains(ReadFlags::CLOSE_WRITE) {
        EventKind::CloseWrite
    } else if mask.contains(ReadFlags::MODIFY) {
        EventKind::Modify
    } else if mask.contains(ReadFlags::ATTRIB) {
        EventKind::Attrib
    } else {
        EventKind::Other { mask: mask.bits() }
    };

    if kind == EventKind::QueueOverflow {
        return DecodedEvent {
            wd: -1,
            kind,
            name: None,
        };
    }

    DecodedEvent {
        wd: raw.wd,
        kind,
        name: raw.name.map(<[u8]>::to_vec),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(mask: ReadFlags, cookie: u32, name: Option<&[u8]>) -> RawEvent<'_> {
        RawEvent {
            wd: 9,
            mask,
            cookie,
            name,
        }
    }

    fn kind(mask: ReadFlags) -> EventKind {
        decode(raw(mask, 0, None)).kind
    }

    #[test]
    fn decodes_every_dedicated_kind() {
        assert_eq!(kind(ReadFlags::CREATE), EventKind::Create);
        assert_eq!(kind(ReadFlags::DELETE), EventKind::Delete);
        assert_eq!(kind(ReadFlags::MODIFY), EventKind::Modify);
        assert_eq!(kind(ReadFlags::ATTRIB), EventKind::Attrib);
        assert_eq!(kind(ReadFlags::CLOSE_WRITE), EventKind::CloseWrite);
        assert_eq!(
            kind(ReadFlags::MOVED_FROM),
            EventKind::MovedFrom { cookie: 0 }
        );
        assert_eq!(kind(ReadFlags::MOVED_TO), EventKind::MovedTo { cookie: 0 });
        assert_eq!(kind(ReadFlags::DELETE_SELF), EventKind::DeleteSelf);
        assert_eq!(kind(ReadFlags::MOVE_SELF), EventKind::MoveSelf);
        assert_eq!(kind(ReadFlags::UNMOUNT), EventKind::Unmount);
        assert_eq!(kind(ReadFlags::QUEUE_OVERFLOW), EventKind::QueueOverflow);
        assert_eq!(kind(ReadFlags::IGNORED), EventKind::Ignored);
    }

    #[test]
    fn keeps_cookie_for_moved_events() {
        assert_eq!(
            decode(raw(ReadFlags::MOVED_FROM, 42, Some(b"a"))).kind,
            EventKind::MovedFrom { cookie: 42 }
        );
        assert_eq!(
            decode(raw(ReadFlags::MOVED_TO, 42, Some(b"b"))).kind,
            EventKind::MovedTo { cookie: 42 }
        );
    }

    #[test]
    fn overflow_is_normalized_to_wd_minus_one_without_name() {
        let event = decode(raw(ReadFlags::QUEUE_OVERFLOW, 0, Some(b"ignored")));
        assert_eq!(event.wd, -1);
        assert_eq!(event.kind, EventKind::QueueOverflow);
        assert_eq!(event.name, None);
    }

    #[test]
    fn ignored_has_priority_over_delete_self() {
        // The kernel sends IN_DELETE_SELF and IN_IGNORED as separate records,
        // but a combined mask must still be decoded deterministically.
        let mask = ReadFlags::DELETE_SELF | ReadFlags::IGNORED;
        assert_eq!(kind(mask), EventKind::Ignored);
    }

    #[test]
    fn keeps_raw_non_utf8_name_bytes() {
        let event = decode(raw(ReadFlags::CREATE, 0, Some(b"\xff\xfe.txt")));
        assert_eq!(event.name.as_deref(), Some(&b"\xff\xfe.txt"[..]));
    }

    #[test]
    fn unknown_bits_fall_back_to_other() {
        let event = decode(raw(ReadFlags::ACCESS, 0, None));
        assert_eq!(
            event.kind,
            EventKind::Other {
                mask: ReadFlags::ACCESS.bits()
            }
        );
    }

    #[test]
    fn ends_watch_only_for_terminal_events() {
        let terminal = [
            EventKind::Ignored,
            EventKind::DeleteSelf,
            EventKind::Unmount,
        ];
        for kind in terminal {
            assert!(
                DecodedEvent {
                    wd: 1,
                    kind,
                    name: None
                }
                .ends_watch()
            );
        }
        for kind in [
            EventKind::Create,
            EventKind::MoveSelf,
            EventKind::QueueOverflow,
        ] {
            assert!(
                !DecodedEvent {
                    wd: 1,
                    kind,
                    name: None
                }
                .ends_watch()
            );
        }
    }
}
