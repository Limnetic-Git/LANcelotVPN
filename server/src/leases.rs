use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LEASES: usize = 200_000;
pub const MIN_ID: u16 = 2;
pub const MAX_ID: u16 = 65_534;

type RoomHash = [u8; 32];
type Token = [u8; 16];

struct Lease {
    token: Token,
    /// Unix timestamp in seconds
    last_seen: u64,
}

/// Virtual IP pinning per device. Unlike the online peer list,
/// it survives client disconnects and server restarts.
#[derive(Default)]
pub struct Leases {
    /// None — keep in memory only
    path: Option<PathBuf>,
    rooms: HashMap<RoomHash, HashMap<u16, Lease>>,
    dirty: bool,
}

impl Leases {
    /// Line format: `<room_hash> <id> <token> <last_seen>`
    pub fn load(path: PathBuf) -> io::Result<Self> {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut rooms: HashMap<RoomHash, HashMap<u16, Lease>> = HashMap::new();
        for (i, line) in text.lines().enumerate() {
            match parse_line(line) {
                Some((room, id, lease)) => {
                    rooms.entry(room).or_default().insert(id, lease);
                }
                None => eprintln!("{}:{}: corrupted line, skipping", path.display(), i + 1),
            }
        }
        Ok(Self {
            path: Some(path),
            rooms,
            dirty: false,
        })
    }

    /// Returns the ID pinned to this device, or pins a new one.
    /// Someone else's ID is reassigned only when none are free and its owner is offline.
    pub fn claim(
        &mut self,
        room_hash: RoomHash,
        token: Token,
        preferred: u16,
        is_online: impl Fn(u16) -> bool,
    ) -> Option<u16> {
        let room = self.rooms.entry(room_hash).or_default();
        let own = room.iter().find(|(_, l)| l.token == token);
        let id = own
            .map(|(id, _)| *id)
            .or_else(|| {
                std::iter::once(preferred)
                    .chain(MIN_ID..=MAX_ID)
                    .find(|id| (MIN_ID..=MAX_ID).contains(id) && !room.contains_key(id))
            })
            .or_else(|| {
                room.iter()
                    .filter(|(id, _)| !is_online(**id))
                    .min_by_key(|(_, l)| l.last_seen)
                    .map(|(id, _)| *id)
            })?;
        let last_seen = now();
        room.insert(id, Lease { token, last_seen });
        self.dirty = true;
        Some(id)
    }

    pub fn touch(&mut self, room_hash: &RoomHash, id: u16) {
        if let Some(lease) = self.rooms.get_mut(room_hash).and_then(|r| r.get_mut(&id)) {
            lease.last_seen = now();
            self.dirty = true;
        }
    }

    /// Prevents the file from growing indefinitely by forgetting the devices
    /// that have been offline the longest.
    pub fn trim(&mut self, is_online: impl Fn(&RoomHash, u16) -> bool) {
        let total: usize = self.rooms.values().map(HashMap::len).sum();
        if total <= MAX_LEASES {
            return;
        }
        let mut offline: Vec<(u64, RoomHash, u16)> = Vec::new();
        for (room_hash, room) in &self.rooms {
            for (&id, lease) in room {
                if !is_online(room_hash, id) {
                    offline.push((lease.last_seen, *room_hash, id));
                }
            }
        }
        offline.sort_unstable();
        for (_, room_hash, id) in offline.into_iter().take(total - MAX_LEASES / 10 * 9) {
            if let Some(room) = self.rooms.get_mut(&room_hash) {
                room.remove(&id);
            }
        }
        self.rooms.retain(|_, room| !room.is_empty());
        self.dirty = true;
    }

    pub fn save_if_changed(&mut self) {
        if !self.dirty {
            return;
        }
        match self.save() {
            Ok(()) => self.dirty = false,
            Err(e) => eprintln!("Failed to save pinned IPs: {e}"),
        }
    }

    fn save(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let tmp = path.with_extension("tmp");
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = BufWriter::new(options.open(&tmp)?);
        for (room_hash, room) in &self.rooms {
            for (id, lease) in room {
                writeln!(
                    out,
                    "{} {id} {} {}",
                    to_hex(room_hash),
                    to_hex(&lease.token),
                    lease.last_seen
                )?;
            }
        }
        out.into_inner()?.sync_all()?;
        fs::rename(tmp, path)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn parse_line(line: &str) -> Option<(RoomHash, u16, Lease)> {
    let mut parts = line.split(' ');
    let room_hash = from_hex(parts.next()?)?;
    let id = parts
        .next()?
        .parse()
        .ok()
        .filter(|id| (MIN_ID..=MAX_ID).contains(id))?;
    let token = from_hex(parts.next()?)?;
    let last_seen = parts.next()?.parse().ok()?;
    Some((room_hash, id, Lease { token, last_seen }))
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let mut out = [0u8; N];
    if text.len() != N * 2 {
        return None;
    }
    for (byte, pair) in out.iter_mut().zip(text.as_bytes().as_chunks::<2>().0) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOM: RoomHash = [7; 32];

    #[test]
    fn full_room_evicts_only_the_oldest_offline_device() {
        let mut leases = Leases::default();
        let mut room = HashMap::new();
        for id in MIN_ID..=MAX_ID {
            room.insert(
                id,
                Lease {
                    token: [(id >> 8) as u8, id as u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                    last_seen: 100,
                },
            );
        }
        room.get_mut(&10).unwrap().last_seen = 1;
        room.get_mut(&20).unwrap().last_seen = 2;
        leases.rooms.insert(ROOM, room);

        assert_eq!(leases.claim(ROOM, [255; 16], 0, |_| true), None);
        assert_eq!(leases.claim(ROOM, [255; 16], 0, |id| id == 10), Some(20));
    }

    #[test]
    fn survives_reload_and_skips_damaged_lines() {
        let path = std::env::temp_dir().join(format!("lancelot-leases-{}", std::process::id()));
        let mut leases = Leases::load(path.clone()).unwrap();
        assert_eq!(leases.claim(ROOM, [1; 16], 0, |_| false), Some(2));
        assert_eq!(leases.claim(ROOM, [2; 16], 512, |_| false), Some(512));
        leases.save_if_changed();

        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("garbage\n");
        fs::write(&path, text).unwrap();

        let mut leases = Leases::load(path.clone()).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(leases.claim(ROOM, [3; 16], 2, |_| false), Some(3));
        assert_eq!(leases.claim(ROOM, [2; 16], 0, |_| false), Some(512));
        assert_eq!(leases.claim(ROOM, [1; 16], 0, |_| false), Some(2));
    }
}
