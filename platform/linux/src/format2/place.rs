// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Which mount belongs to a group, and how it goes away without another one.
//!
//! The FUSE library unmounts by path, on request and also by itself when a session ends or
//! is dropped. By then the path can lead to a mount of somebody else. But it leaves
//! everything alone once its connection has ended, and it always calls
//! [`destroy`](fuser::Filesystem::destroy) before it unmounts by itself. So the mount asks the
//! library for no unmount at all. A [`Place`] does it, after a look at the table of mounts,
//! and [`Place::guard`] in `destroy` leaves nothing to do for the library.
//!
//! **The mount is known by its source**, the name that the table shows in front of its options.
//! Each session has one of its own with a random number. See [`source`]. The kernel keeps it
//! as long as the mount is there, also without a server and at another path, and no later
//! mount gets it. The numbers of the kernel for a mount and its device go to later mounts.
//! So they only pick one of several mounts with the source, and count only together with it.
//!
//! An unmount takes what is mounted on top or below with it, even if it is asked for
//! through an open file. So with anything there, only the connection is ended, and the mount
//! stays without a server. That needs the control files of FUSE. The kernel has no unmount
//! under a condition, so something that is mounted between the look and the unmount is
//! not safe.
//!
//! Nothing here sends a request to a mount that can be without a server.

use super::start::is_dead;
use nix::{
    errno::Errno,
    fcntl::OFlag,
    mount::{MntFlags, umount2},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::statfs::fstatfs,
};
use std::{
    env,
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{ffi::OsStringExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, MutexGuard, OnceLock, PoisonError},
    thread::sleep,
    time::Duration,
};

/// The source of the mount of a group: this program, a random number of the whole mount, and the
/// group. No other session has the same one.
fn source(mark: u64, group: u32) -> String {
    format!("astrafs-{mark:016x}-{group}")
}

/// A random number for [`Place::new`].
pub(super) fn mark() -> io::Result<u64> {
    let mut mark = [0; 8];
    fs::File::open("/dev/urandom")?.read_exact(&mut mark)?;
    Ok(u64::from_ne_bytes(mark))
}

/// The end of a connection comes with the unmount, unless somebody still uses the mount.
const SOON: Duration = Duration::from_millis(100);

/// One line of `/proc/self/mountinfo`.
struct Line<'t> {
    mount: u64,
    parent: u64,
    /// The major number is 0 for a file system without a disk.
    device: (u32, u32),
    at: PathBuf,
    kind: &'t [u8],
    source: &'t [u8],
}

/// In a path of the table some bytes are a backslash and three octal digits.
fn path(text: &[u8]) -> PathBuf {
    let (mut bytes, mut rest) = (Vec::with_capacity(text.len()), text);
    loop {
        rest = match rest {
            [
                b'\\',
                a @ b'0'..=b'3',
                b @ b'0'..=b'7',
                c @ b'0'..=b'7',
                tail @ ..,
            ] => {
                bytes.push(((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0'));
                tail
            }
            [byte, tail @ ..] => {
                bytes.push(*byte);
                tail
            }
            [] => return OsString::from_vec(bytes).into(),
        };
    }
}

fn lines(table: &[u8]) -> impl Iterator<Item = Line<'_>> {
    let number = |field: &[u8]| str::from_utf8(field).ok()?.parse::<u64>().ok();
    let part = |field: &str| field.parse::<u32>().ok();
    table.split(|b| *b == b'\n').filter_map(move |line| {
        let mut fields = line.split(|b| *b == b' ');
        let (mount, parent) = (number(fields.next()?)?, number(fields.next()?)?);
        let (major, minor) = str::from_utf8(fields.next()?).ok()?.split_once(':')?;
        Some(Line {
            mount,
            parent,
            device: (part(major)?, part(minor)?),
            at: path(fields.nth(1)?),
            // Behind it are the options, any number of tags, and a hyphen.
            kind: fields.by_ref().skip_while(|f| *f != b"-").nth(1)?,
            source: fields.next()?,
        })
    })
}

fn table() -> io::Result<Vec<u8>> {
    fs::read("/proc/self/mountinfo")
}

/// Open a directory as a place only. The kernel sends no request for this.
fn open(at: &Path) -> io::Result<fs::File> {
    let flags = OFlag::O_PATH | OFlag::O_DIRECTORY;
    let mut options = fs::OpenOptions::new();
    options.read(true).custom_flags(flags.bits()).open(at)
}

/// The mount that an open file is on.
fn mount_of(file: &fs::File) -> io::Result<u64> {
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
    let id = info.lines().find_map(|line| line.strip_prefix("mnt_id:"));
    id.and_then(|id| id.trim().parse().ok())
        .ok_or_else(|| io::Error::other("the kernel does not name the mount of a file"))
}

/// The mount that a path leads to, and the directory there without links.
fn end_of(at: &Path) -> io::Result<Option<(u64, PathBuf)>> {
    match open(at) {
        Ok(file) => {
            let path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            Ok(Some((mount_of(&file)?, path)))
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The numbers of a mount. Later mounts can have them, too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Id {
    mount: u64,
    device: (u32, u32),
}

/// The mounts of one session. That is one, but somebody can bind it to another directory, and
/// the kernel does so itself if the mount below it is shared with another one.
fn own<'t>(table: &'t [u8], source: &str) -> impl Iterator<Item = Line<'t>> {
    lines(table).filter(move |l| l.kind == b"fuse" && l.source == source.as_bytes())
}

/// The mount that the library has made at `at`, on the mount `below`. It can be somewhere else
/// already. With several mounts of the session only one that is still there is the right one.
fn made(table: &[u8], source: &str, below: u64, at: &Path) -> io::Result<Id> {
    let id = |line: Line<'_>| Id {
        mount: line.mount,
        device: line.device,
    };
    let mut all = own(table, source);
    match (all.next(), all.next()) {
        (None, _) => Err(io::Error::other("the new mount is not in the table")),
        (Some(one), None) => Ok(id(one)),
        (Some(_), Some(_)) => {
            let mut here = own(table, source).filter(|l| l.parent == below && l.at == at);
            match (here.next(), here.next()) {
                (Some(one), None) => Ok(id(one)),
                _ => Err(io::Error::other(
                    "there are several mounts of its session, and none is certain to be the first",
                )),
            }
        }
    }
}

/// What an unmount at the path of a group would hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leads {
    /// The mount of the group.
    Here,
    /// No mount.
    Nowhere,
    /// The mount of somebody else, or one that was never seen.
    Elsewhere,
    /// The path cannot be followed.
    Unknown,
}

/// The mount of a group and its path at one moment.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    leads: Leads,
    /// Where the mount of the group is. None if that is unmounted.
    now: Option<PathBuf>,
    /// Something is mounted here on top of it or below it.
    on_it: Option<PathBuf>,
}

/// `end` is what the path of the group leads to. See [`end_of`]. Without an `id` the mount was
/// never seen.
fn judge(table: &[u8], source: &str, id: Option<u64>, end: Option<&(u64, PathBuf)>) -> Seen {
    let own = own(table, source).find(|l| Some(l.mount) == id);
    let number = own.as_ref().map(|line| line.mount);
    let now = own.map(|line| line.at);
    let leads = match end {
        Some((mount, _)) if number == Some(*mount) => Leads::Here,
        Some((mount, at)) if lines(table).any(|l| l.mount == *mount && l.at == *at) => {
            Leads::Elsewhere
        }
        // The path can still lead somewhere, but not to the root of a mount.
        _ => Leads::Nowhere,
    };
    Seen {
        leads,
        now,
        on_it: number.and_then(|number| on(table, number)),
    }
}

/// What is mounted on top of a mount or below it.
fn on(table: &[u8], mount: u64) -> Option<PathBuf> {
    let mut on = lines(table).filter(|l| l.parent == mount && l.mount != mount);
    on.next().map(|line| line.at)
}

/// What hides a mount from its path: another one there or at a directory above it, on the
/// same mount below.
fn hider(table: &[u8], mount: u64) -> Option<PathBuf> {
    let own = lines(table).find(|l| l.mount == mount)?;
    let mut beside = lines(table).filter(|l| l.parent == own.parent && l.mount != mount);
    beside
        .find(|l| own.at.starts_with(&l.at))
        .map(|line| line.at)
}

/// Why a mount could not go. The text comes after its name.
#[derive(Debug)]
pub(super) enum Held {
    /// Something else is mounted at the second path. It is still there.
    Shared(PathBuf, PathBuf),
    /// The path of the mount, and what the system says.
    Refused(PathBuf, io::Error),
    /// It is unmounted, and a process still uses it.
    Used,
    /// Nobody knows where the mount with this source is.
    Unknown(String, io::Error),
}

impl fmt::Display for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shared(at, other) => {
                let (at, other) = (at.display(), other.display());
                write!(
                    f,
                    "stays at {at}, because {other} belongs to another mount, which was left alone. \
                     The command waits. When nobody needs the other one, unmount it, and then this \
                     one with `fusermount3 -u {at}`"
                )
            }
            Self::Refused(at, error) => {
                let at = at.display();
                write!(
                    f,
                    "cannot be unmounted: {error}. If the command does not end, unmount it by hand \
                     with `fusermount3 -u {at}`"
                )
            }
            Self::Used => write!(
                f,
                "is unmounted, but a process still uses it. The command waits for that process"
            ),
            Self::Unknown(source, error) => write!(
                f,
                "cannot be found: {error}. Nothing was unmounted. If the command does not end, look \
                 for it with `findmnt -S {source}`"
            ),
        }
    }
}

/// What is left of a mount after the end of its session.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Left {
    Nothing,
    /// A mount without a server. Only an unmount from outside removes it.
    Dead(PathBuf),
    /// The same at the first path, and another mount at the second one, on it or in the way.
    Shared(PathBuf, PathBuf),
    /// The table of mounts cannot be read, or the mount is in it and says nothing about itself.
    Unknown,
}

/// The connection of a mount, as far as its [`Place`] can see it.
enum Connection {
    /// The library has not given it away yet.
    New,
    /// This copy keeps the connection alive like that of the library.
    Open(OwnedFd),
    /// The library gives up its own next. See [`Place::guard`].
    Over,
}

/// The mount of one group, from right before it to its end.
pub(super) struct Place {
    pub group: u32,
    pub dir: PathBuf,
    /// The source of its mount. See [`source`].
    pub source: String,
    /// The mount that has the directory.
    below: u64,
    id: OnceLock<Id>,
    connection: Mutex<Connection>,
    /// The test does not let it end a connection.
    #[cfg(test)]
    uncut: bool,
}

impl Place {
    /// Right before the mount at `dir`, a path without links. `mark` comes from [`mark`].
    pub fn new(group: u32, dir: &Path, mark: u64) -> io::Result<Self> {
        Ok(Self {
            group,
            dir: dir.into(),
            source: source(mark, group),
            below: mount_of(&open(dir)?)?,
            id: OnceLock::new(),
            connection: Mutex::new(Connection::New),
            #[cfg(test)]
            uncut: super::starts::uncut(),
        })
    }

    /// Find the new mount, once. This takes memory for a moment, so it must not come while
    /// the room of a session is free for the library: also what is given back would split it.
    pub fn remember(&self) -> io::Result<()> {
        if self.id.get().is_some() {
            return Ok(());
        }
        let made = made(&self.table()?, &self.source, self.below, &self.dir)?;
        let _ = self.id.set(made);
        Ok(())
    }

    fn table(&self) -> io::Result<Vec<u8>> {
        #[cfg(test)]
        super::starts::sees(&self.dir)?;
        table()
    }

    /// Take a copy of the connection.
    pub fn connect(&self, connection: OwnedFd) {
        *self.lock() = Connection::Open(connection);
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the connection has ended, now or within `time`. Before the library shows it
    /// nobody knows.
    fn is_over(&self, time: Duration) -> bool {
        let connection = self.lock();
        let connection = match &*connection {
            Connection::New => return false,
            Connection::Open(file) => file,
            Connection::Over => return true,
        };
        let time = PollTimeout::try_from(time).unwrap_or(PollTimeout::ZERO);
        let mut file = [PollFd::new(connection.as_fd(), PollFlags::empty())];
        // As in the library: the kernel says this only of a connection that has ended.
        poll(&mut file, time).is_ok_and(|n| n != 0)
            && file[0]
                .revents()
                .is_some_and(|r| r.contains(PollFlags::POLLERR))
    }

    /// Whether there is certainly a connection.
    fn is_alive(&self) -> bool {
        matches!(*self.lock(), Connection::Open(_)) && !self.is_over(Duration::ZERO)
    }

    /// The mount in the way to this one at `at`. That is `at` itself if nothing better is known.
    fn hidden_by(&self, at: PathBuf) -> PathBuf {
        let hider = match (self.id.get(), self.table()) {
            (Some(id), Ok(table)) => hider(&table, id.mount),
            _ => None,
        };
        hider.unwrap_or(at)
    }

    /// The number of its mount.
    fn number(&self) -> io::Result<u64> {
        let unknown = || io::Error::other("its mount was never seen");
        self.id.get().map(|id| id.mount).ok_or_else(unknown)
    }

    /// Whether an open file is on this mount of the session. The file keeps the number of its
    /// mount taken, so this stays true.
    fn has(&self, file: &fs::File, mount: u64) -> io::Result<bool> {
        let table = self.table()?;
        Ok(mount_of(file)? == mount && own(&table, &self.source).any(|l| l.mount == mount))
    }

    fn look(&self) -> io::Result<Seen> {
        // First the path, so that a mount that it leads to is in the table.
        let end = end_of(&self.dir);
        let seen = judge(
            &self.table()?,
            &self.source,
            self.number().ok(),
            end.as_ref().ok().and_then(Option::as_ref),
        );
        Ok(match end {
            Ok(_) => seen,
            // The table still says where the mount is.
            Err(_) => Seen {
                leads: Leads::Unknown,
                ..seen
            },
        })
    }

    /// Whether the path of the group leads to its mount.
    pub fn leads(&self) -> io::Result<bool> {
        self.number()?;
        match self.look()?.leads {
            Leads::Unknown => Err(end_of(&self.dir)
                .err()
                .unwrap_or_else(|| io::Error::other("its path has just changed"))),
            leads => Ok(leads == Leads::Here),
        }
    }

    /// Whether the mount is still there, and the path leads somewhere else.
    pub fn is_passed(&self) -> bool {
        self.look().is_ok_and(|seen| {
            matches!(seen.leads, Leads::Nowhere | Leads::Elsewhere) && seen.now.is_some()
        })
    }

    /// Unmount exactly this mount, wherever it is, or at least end its connection. Nothing
    /// else is unmounted. Then the session of the library ends. On an error it goes on.
    pub fn release(&self) -> Result<(), Held> {
        if self.is_over(Duration::ZERO) {
            return Ok(());
        }
        // The start can fail between the mount and the first look at it.
        if let Err(error) = self.remember() {
            // Without a certain mount there is no unmount. The connection has only one device.
            return match self.cut() {
                true => Ok(()),
                false => Err(Held::Unknown(self.source.clone(), error)),
            };
        }
        let mut held = Held::Used;
        // Again after a change in between.
        for _ in 0..3 {
            let seen = match self.look() {
                Ok(seen) => seen,
                Err(error) => {
                    held = Held::Unknown(self.source.clone(), error);
                    break;
                }
            };
            let Some(at) = seen.now else {
                held = Held::Used;
                break;
            };
            if self.is_over(Duration::ZERO) {
                return Ok(());
            }
            if let Some(other) = seen.on_it {
                held = Held::Shared(at, other);
                break;
            }
            // Something can be mounted above its directory. Then this path leads there.
            match self.unmount(&at) {
                Ok(true) if self.is_over(SOON) => return Ok(()),
                Ok(true) => {}
                Ok(false) => held = Held::Shared(at.clone(), self.hidden_by(at)),
                Err(error) => {
                    held = Held::Refused(at, error);
                    break;
                }
            }
        }
        // A refusal is worth a message even if the connection can be ended.
        if !self.cut() || matches!(held, Held::Refused(..)) {
            return Err(held);
        }
        Ok(())
    }

    /// Unmount at `at` if that leads to this mount. Otherwise false.
    fn unmount(&self, at: &Path) -> io::Result<bool> {
        let file = open(at)?;
        if !self.has(&file, self.number()?)? {
            return Ok(false);
        }
        // Through the open file, so a path that changes now does not matter.
        let exact = format!("/proc/self/fd/{}", file.as_raw_fd());
        match umount2(exact.as_str(), MntFlags::MNT_DETACH) {
            // It still belongs to nobody else, but only the helper may unmount it. That
            // takes a path.
            Err(Errno::EPERM) => {}
            result => return Ok(result.map(|()| true)?),
        }
        drop(file);
        help(at).map(|()| true)
    }

    /// End the connection and leave the mount. False if that is not possible.
    fn cut(&self) -> bool {
        #[cfg(test)]
        if self.uncut {
            return false;
        }
        let Ok(table) = self.table() else {
            return false;
        };
        // All mounts of a session have its device, and a connection has the minor number of that.
        // It can be without a mount while a process still uses it.
        let device = own(&table, &self.source).map(|l| l.device).next();
        let Some(device) = device.or(self.id.get().map(|id| id.device)) else {
            return false;
        };
        let name = device.1.to_string();
        lines(&table).filter(|l| l.kind == b"fusectl").any(|line| {
            let file = line.at.join(&name).join("abort");
            let Ok(mut file) = fs::OpenOptions::new().write(true).open(file) else {
                return false;
            };
            // The file belongs to the connection that had the number when it was opened. That
            // was this one if it, or a mount of its session, still has the number.
            let has = |table: Vec<u8>| own(&table, &self.source).any(|l| l.device == device);
            let is_own = self.is_alive() || self.table().is_ok_and(has);
            is_own && file.write_all(b"1").is_ok() && self.is_over(SOON)
        })
    }

    /// Whether an unmount by path would take nothing but this mount, or nothing at all. What
    /// nobody can say counts as harm.
    fn is_harmless(&self) -> bool {
        self.look().is_ok_and(|seen| match seen.leads {
            Leads::Here => seen.on_it.is_none(),
            Leads::Nowhere => true,
            Leads::Elsewhere | Leads::Unknown => false,
        })
    }

    /// Before the library unmounts by itself: end the connection, or wait until its unmount
    /// does no harm. Gives up the copy of the connection.
    pub fn guard(&self) {
        // If the library has failed during the mount.
        let _ = self.remember();
        let mut said = false;
        while !self.is_over(Duration::ZERO) {
            let held = self.release();
            if held.is_ok() || self.is_harmless() {
                break;
            }
            if let (Err(held), false) = (held, said) {
                said = true;
                eprintln!("astrafs: group {}: its mount {held}", self.group);
            }
            sleep(SOON);
        }
        *self.lock() = Connection::Over;
    }

    /// Look for the mount after the end of its session. A mount with its source is left of it,
    /// wherever that is, and without one in the table nothing is left. No question goes to a
    /// mount of somebody else.
    pub fn left(&self) -> Left {
        let Ok(table) = self.table() else {
            return Left::Unknown;
        };
        let Some((mount, at)) = rest(&table, &self.source, self.number().ok()) else {
            return Left::Nothing;
        };
        if let Some(other) = on(&table, mount) {
            return Left::Shared(at, other);
        }
        let file = open(&at).ok();
        let is_here = file.as_ref().map(|file| self.has(file, mount));
        let (Some(file), Some(Ok(true))) = (file, is_here) else {
            // Its path does not lead there.
            return match hider(&table, mount) {
                Some(other) => Left::Shared(at, other),
                None => Left::Unknown,
            };
        };
        // With a server that nobody runs any more a question would wait.
        if self.is_alive() {
            return Left::Unknown;
        }
        match fstatfs(&file) {
            Err(error) if is_dead(error) => Left::Dead(at),
            Ok(_) | Err(_) => Left::Unknown,
        }
    }
}

/// What is left of a session in the table: the mount with this number if it is there, or else
/// any other with the source.
fn rest(table: &[u8], source: &str, id: Option<u64>) -> Option<(u64, PathBuf)> {
    let one = own(table, source).find(|l| Some(l.mount) == id);
    one.or_else(|| own(table, source).next())
        .map(|line| (line.mount, line.at))
}

/// Unmount by path with the helper of FUSE, for a user who may not do it.
fn help(at: &Path) -> io::Result<()> {
    let run = |program: &OsStr| {
        let mut command = Command::new(program);
        command.args(["-u", "-q", "-z", "--"]).arg(at);
        command.stdin(Stdio::null()).stdout(Stdio::null()).output()
    };
    // The same choice as in the library.
    let out = match env::var_os("FUSERMOUNT_PATH") {
        Some(program) => run(&program),
        None => run("fusermount3".as_ref()).or_else(|e| match e.kind() {
            io::ErrorKind::NotFound => run("fusermount".as_ref()),
            _ => Err(e),
        }),
    }?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let text = format!("the helper failed ({}) {}", out.status, said.trim());
    Err(io::Error::other(text.trim_end().to_owned()))
}

impl Left {
    /// The sentence for an error message. Nothing if nothing is left.
    pub fn advice(&self, place: &Place) -> String {
        let group = place.group;
        match self {
            Self::Nothing => String::new(),
            Self::Dead(at) => format!(
                " A dead mount of group {group} is left. Remove it with `fusermount3 -u {}`.",
                at.display()
            ),
            Self::Shared(at, other) => format!(
                " A dead mount of group {group} is left at {at}, because {} belongs to another \
                 mount, which was left alone. When nobody needs that, unmount it, and then remove \
                 the dead one with `fusermount3 -u {at}`.",
                other.display(),
                at = at.display()
            ),
            Self::Unknown => format!(
                " Nobody can tell whether a dead mount of group {group} is left. If there is one, \
                 `findmnt -S {}` shows where.",
                place.source
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::ffi::OsStrExt, thread};

    const DISK: &str = "28 1 254:0 / / rw - ext4 /dev/root rw\n";
    const OWN: &str = "57 28 0:47 / /m/a rw,nosuid shared:9 master:2 - fuse astrafs-00000000000000a1-1 rw,user_id=0\n";
    const SOURCE: &str = "astrafs-00000000000000a1-1";

    fn seen(more: &[&str], own: &str, end: Option<(u64, &str)>) -> Seen {
        let table = [&[DISK, own], more].concat().concat();
        let end = end.map(|(mount, at)| (mount, at.into()));
        judge(table.as_bytes(), SOURCE, Some(57), end.as_ref())
    }

    /// Every way in which the path `/m/a` of a group and its mount can part.
    #[test]
    fn a_mount_is_known_by_its_source() {
        let at = |path: &str| Some(PathBuf::from(path));
        let cover = "60 57 0:50 / /m/a rw - tmpfs none rw\n";
        let below = "61 57 0:51 / /m/a/sub rw - fuse sshfs rw\n";
        let disk = "62 57 254:0 /x /m/a rw - ext4 /dev/root rw\n";
        let above = "63 28 0:52 / /m rw - tmpfs none rw\n";
        let moved = OWN.replace("/m/a", "/moved/a");
        let stranger = "64 28 0:53 / /m/a rw - fuse astrafs-00000000000000b2-1 rw\n";
        // A later mount of another session with both numbers.
        let later = OWN.replace("00a1", "00b2");
        let cases = [
            (
                seen(&[], OWN, Some((57, "/m/a"))),
                Leads::Here,
                at("/m/a"),
                None,
            ),
            (
                seen(&[below], OWN, Some((57, "/m/a"))),
                Leads::Here,
                at("/m/a"),
                at("/m/a/sub"),
            ),
            (
                seen(&[cover], OWN, Some((60, "/m/a"))),
                Leads::Elsewhere,
                at("/m/a"),
                at("/m/a"),
            ),
            (
                seen(&[disk], OWN, Some((62, "/m/a"))),
                Leads::Elsewhere,
                at("/m/a"),
                at("/m/a"),
            ),
            // Hidden below something that has the directory `a`, or not.
            (
                seen(&[above], OWN, Some((63, "/m/a"))),
                Leads::Nowhere,
                at("/m/a"),
                None,
            ),
            (seen(&[above], OWN, None), Leads::Nowhere, at("/m/a"), None),
            (
                seen(&[], &moved, Some((28, "/m/a"))),
                Leads::Nowhere,
                at("/moved/a"),
                None,
            ),
            (
                seen(&[], &moved, None),
                Leads::Nowhere,
                at("/moved/a"),
                None,
            ),
            (
                seen(&[stranger], &moved, Some((64, "/m/a"))),
                Leads::Elsewhere,
                at("/moved/a"),
                None,
            ),
            // A link leads to a mount somewhere else.
            (
                seen(&[above], &moved, Some((63, "/m"))),
                Leads::Elsewhere,
                at("/moved/a"),
                None,
            ),
            (
                seen(&[], "", Some((28, "/m/a"))),
                Leads::Nowhere,
                None,
                None,
            ),
            (
                seen(&[stranger], "", Some((64, "/m/a"))),
                Leads::Elsewhere,
                None,
                None,
            ),
            (
                seen(&[], &later, Some((57, "/m/a"))),
                Leads::Elsewhere,
                None,
                None,
            ),
        ];
        for (number, (seen, leads, now, on_it)) in cases.into_iter().enumerate() {
            assert_eq!(seen, Seen { leads, now, on_it }, "{number}");
        }
    }

    /// A mount that nobody has seen, with a pipe for its connection: the kernel reports the
    /// end of both in the same way. The library must not unmount what could be another one.
    #[test]
    fn what_was_never_seen_is_not_unmounted() {
        let dir = tempfile::tempdir().unwrap();
        let place = |at: &Path| {
            let (reader, writer) = std::io::pipe().unwrap();
            let place = Place::new(3, at, 1).unwrap();
            place.connect(writer.into());
            (reader, place)
        };
        // A plain directory. An unmount there fails and hits nothing.
        let (_reader, plain) = place(&dir.path().canonicalize().unwrap());
        assert!(matches!(plain.release(), Err(Held::Unknown(..))));
        assert!(plain.is_harmless() && plain.leads().is_err() && !plain.is_passed());
        plain.guard();
        // Its source is nowhere, so nothing is left.
        assert_eq!(plain.left(), Left::Nothing);
        // The root of a mount of somebody else.
        let (reader, other) = place(Path::new("/"));
        assert!(matches!(other.release(), Err(Held::Unknown(..))));
        assert!(!other.is_harmless() && !other.is_over(Duration::ZERO));
        // A path that cannot be followed.
        let around = dir.path().join("around");
        std::os::unix::fs::symlink(&around, &around).unwrap();
        let (_reader, mut lost) = place(dir.path());
        lost.dir = around;
        assert!(end_of(&lost.dir).is_err() && !lost.is_harmless());
        // The end of the connection ends the wait.
        thread::scope(|scope| {
            let waits = scope.spawn(|| other.guard());
            drop(reader);
            waits.join().unwrap();
        });
        assert!(other.is_over(Duration::ZERO));
        assert_eq!(other.left(), Left::Nothing);
    }

    #[test]
    fn what_hides_a_mount_has_a_name() {
        let hides = |line: &str| hider([DISK, OWN, line].concat().as_bytes(), 57);
        assert_eq!(hides(""), None);
        assert_eq!(
            hides("63 28 0:52 / /m rw - tmpfs none rw\n"),
            Some("/m".into())
        );
        assert_eq!(
            hides("64 28 0:52 / /m/a rw - tmpfs none rw\n"),
            Some("/m/a".into())
        );
        // Beside it, and on another mount.
        assert_eq!(hides("63 28 0:52 / /m/ab rw - tmpfs none rw\n"), None);
        assert_eq!(hides("63 29 0:52 / /m rw - tmpfs none rw\n"), None);
    }

    #[test]
    fn a_path_of_the_table_is_read_exactly() {
        for (text, bytes) in [
            (&b"/a\\040b\\011c\\012d\\134e"[..], &b"/a b\tc\nd\\e"[..]),
            (b"/\xff\\\\04", b"/\xff\\\\04"),
            (b"\\377", b"\xff"),
            (b"\\400\\08", b"\\400\\08"),
        ] {
            assert_eq!(path(text).as_os_str().as_bytes(), bytes);
        }
        let mut all = lines(b"no line\n57 28 0:47 / /m\\040n rw - fuse astrafs-1 rw\n1 2\n");
        let line = all.next().unwrap();
        assert_eq!((line.mount, line.parent, line.device), (57, 28, (0, 47)));
        assert_eq!((line.at, line.kind), ("/m n".into(), &b"fuse"[..]));
        assert_eq!(line.source, b"astrafs-1");
        assert!(all.next().is_none());
    }

    /// Each state that can be left has its own advice.
    #[test]
    fn what_is_left_is_said_exactly() {
        let place = Place::new(7, Path::new("/"), 0xa1).unwrap();
        assert_eq!(place.left(), Left::Nothing);
        assert!(matches!(place.release(), Err(Held::Unknown(..))));
        assert!(place.leads().is_err() && !place.is_passed());
        let said = |left: Left| left.advice(&place);
        assert_eq!(said(Left::Nothing), "");
        assert_eq!(
            said(Left::Dead("/a b".into())),
            " A dead mount of group 7 is left. Remove it with `fusermount3 -u /a b`."
        );
        assert!(
            said(Left::Shared("/a".into(), "/a/sub".into())).starts_with(
                " A dead mount of group 7 is left at /a, because /a/sub belongs to another mount"
            )
        );
        // No path, because nobody knows what is there.
        assert_eq!(
            said(Left::Unknown),
            " Nobody can tell whether a dead mount of group 7 is left. If there is one, `findmnt \
             -S astrafs-00000000000000a1-7` shows where."
        );
    }

    /// The first look at a new mount, when nothing is known but its source and where it was
    /// made. The order of the table does not matter.
    #[test]
    fn a_new_mount_is_found_by_its_source() {
        let moved = OWN.replace("/m/a", "/moved/a");
        // The mount of another session at the path, on the same mount below.
        let other = "64 28 0:53 / /m/a rw - fuse astrafs-00000000000000b2-1 rw\n";
        // Another group of the same start.
        let group = "65 28 0:54 / /m/a rw - fuse astrafs-00000000000000a1-11 rw\n";
        let copy = OWN.replace("57 28", "66 28").replace("/m/a", "/copy");
        let peer = OWN.replace("57 28", "67 30").replace("/m/a", "/peer/m/a");
        let twin = OWN.replace("57 28", "68 28");
        let disk = OWN.replace("- fuse ", "- tmpfs ");
        let own = Some(57);
        for (number, (lines, wanted)) in [
            (vec![OWN], own),
            (vec![&moved], own),
            (vec![OWN, other], own),
            // The reviewed version took 64 here.
            (vec![&moved, other], own),
            (vec![&moved, other, group], own),
            // A copy by hand, and one that the kernel makes for a shared mount below.
            (vec![OWN, &copy], own),
            (vec![OWN, &peer, other], own),
            // Nothing of the session.
            (vec![], None),
            (vec![other, group], None),
            (vec![&disk], None),
            // Several, and none is certain.
            (vec![&moved, &copy], None),
            (vec![&moved, &peer, other], None),
            (vec![OWN, &twin], None),
        ]
        .into_iter()
        .enumerate()
        {
            let around = |all: Vec<&str>| [vec![DISK], all].concat().concat();
            for table in [
                around(lines.clone()),
                around(lines.into_iter().rev().collect()),
            ] {
                let made = made(table.as_bytes(), SOURCE, 28, Path::new("/m/a"));
                assert_eq!(made.ok().map(|id| id.mount), wanted, "{number}");
            }
        }
    }

    /// What the table says after the end of a session.
    #[test]
    fn what_is_left_is_known_by_its_source() {
        let moved = OWN.replace("/m/a", "/moved/a");
        let copy = OWN.replace("57 28", "66 28").replace("/m/a", "/copy");
        // Later mounts with the same numbers, at the known path and at another one.
        let later = OWN.replace("00a1", "00b2");
        let later_moved = moved.replace("00a1", "00b2");
        let foreign = "57 28 0:47 / /m/a rw - fuse sshfs rw\n";
        for (number, (lines, id, wanted)) in [
            (vec![], Some(57), None),
            (vec![OWN], Some(57), Some((57, "/m/a"))),
            (vec![&*moved], Some(57), Some((57, "/moved/a"))),
            (vec![&later], Some(57), None),
            (vec![&later_moved], Some(57), None),
            (vec![foreign], Some(57), None),
            (vec![foreign, &copy], Some(57), Some((66, "/copy"))),
            (vec![&copy, OWN], Some(57), Some((57, "/m/a"))),
            // It was never seen.
            (vec![], None, None),
            (vec![&later], None, None),
            (vec![&moved], None, Some((57, "/moved/a"))),
        ]
        .into_iter()
        .enumerate()
        {
            let table = [DISK, &lines.concat()].concat();
            let wanted = wanted.map(|(mount, at)| (mount, at.into()));
            assert_eq!(rest(table.as_bytes(), SOURCE, id), wanted, "{number}");
        }
    }

    /// Without the table nobody knows anything, and nothing is unmounted.
    #[test]
    fn without_the_table_nothing_is_certain() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::new(7, &dir.path().canonicalize().unwrap(), 1).unwrap();
        assert_eq!(place.left(), Left::Nothing);
        let blind = super::super::starts::Blind::new(&place.dir);
        assert_eq!(place.left(), Left::Unknown);
        assert!(place.remember().is_err() && place.leads().is_err());
        assert!(!place.is_passed() && !place.is_harmless() && !place.cut());
        assert!(matches!(place.release(), Err(Held::Unknown(..))));
        drop(blind);
        assert_eq!(place.left(), Left::Nothing);
    }

    #[test]
    fn each_session_has_its_own_source() {
        let (one, two) = (mark().unwrap(), mark().unwrap());
        assert_ne!(one, two);
        assert_eq!(source(0xa1, 1), SOURCE);
        let all = [(one, 1), (one, 2), (one, 12), (two, 1), (two, 2)];
        let all: std::collections::BTreeSet<_> = all.map(|(m, g)| source(m, g)).into();
        assert_eq!(all.len(), 5);
        // No byte that the table or the helper would write in another way.
        let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
        assert!(all.iter().all(|s| s.bytes().all(plain)));
    }
}
