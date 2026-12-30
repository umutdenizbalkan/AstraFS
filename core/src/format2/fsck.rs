// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! The read-only check of a whole format 2 volume (AFS-META2c.5).
//!
//! It judges the state that recovery would produce: the homes under the images
//! of the accepted transactions. It takes a reader, so it cannot write. The
//! caller owns all memory ([`Memory`]) and gets each [`Finding`] through a
//! [`Sink`]. The check goes on past damage where the rest can still be judged,
//! and says what it could not judge ([`Code::Unchecked`]).
//!
//! For each group:
//!
//! 1. the tails and the ring, with the classifier of recovery;
//! 2. the inode tree, into a table with one slot for each inode;
//! 3. the orphan tree, against that table;
//! 4. the inode tree again, now with each directory and each mapping;
//! 5. links, names and the way from each directory to the root;
//! 6. the bitmap against the owners found, and the summaries.
//!
//! Every tree is walked here with the codecs and nothing else. No conclusion
//! of the allocator, of a tree reader or of the reclaimer is used.
//!
//! **Work.** No recursion. A tree block that passes its checks is entered once
//! in a pass, because its owner and its key range are its own. A reference
//! that fails its check costs one read, and there may be as many failures as
//! the group has blocks. At most two owners for each block are recorded. So
//! reads and steps grow with the size of the group and never with a number
//! that the image claims.
//!
//! [`repair_summaries`] is the only repair: it rewrites derived summary blocks
//! of a volume in which everything else is right.

mod group;
mod names;
mod owners;
mod repair;
mod walk;

pub use names::InodeSlot;
pub use repair::{Repair, RepairError, RepairRefusal, repair_summaries};

use super::{
    envelope::Context,
    error::Error,
    header::{Access, CopiesError, Damage as HeaderDamage, HeaderChoice},
    journal::{
        scan::{DiscardCause, Refusal, ScanError},
        storage::{Damage, Exhausted, Pages, Reservation, ResourceError, Storage},
        tail::{SlotState, Tail},
    },
    layout::GroupLayout,
};
use crate::{Block, ReadBlocks};

/// A table that grows on request, for the parts whose size the image decides.
pub trait Table<T> {
    /// Make slots `0..count` available and keep the earlier ones.
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted>;
    fn slots(&mut self) -> &mut [T];
}

/// A fixed table. It never grows.
impl<T> Table<T> for [T] {
    fn reserve(&mut self, count: usize) -> Result<(), Exhausted> {
        if count <= self.len() {
            Ok(())
        } else {
            Err(Exhausted)
        }
    }

    fn slots(&mut self) -> &mut [T] {
        self
    }
}

/// The fixed pages of a check, besides those of the journal: a path of at most
/// eight blocks in the inode or orphan tree, one in the tree of an inode, the
/// names of one hash bucket, a filter over the pinned homes and two pages for a
/// bitmap block and a summary, or a data block.
#[derive(Debug, Clone)]
pub struct Buffers {
    pub(crate) outer: [Block; 8],
    pub(crate) inner: [Block; 8],
    pub(crate) names: [Block; 8],
    pub(crate) filter: Block,
    pub(crate) work: [Block; 2],
}

impl Default for Buffers {
    fn default() -> Self {
        Self {
            outer: [[0; 4096]; 8],
            inner: [[0; 4096]; 8],
            names: [[0; 4096]; 8],
            filter: [0; 4096],
            work: [[0; 4096]; 2],
        }
    }
}

/// All memory of a check. Each group uses it again.
///
/// | Part | Needs |
/// | --- | --- |
/// | `journal` | [`Reservation::for_group`] |
/// | `owned` | [`owned_words`], one bit for each dynamic block |
/// | `inodes` | one [`InodeSlot`] of 32 bytes for each inode |
/// | `buffers` | 27 pages |
pub struct Memory<'a, P: Pages + ?Sized> {
    pub journal: Storage<'a, P>,
    pub owned: &'a mut dyn Table<u64>,
    pub inodes: &'a mut dyn Table<InodeSlot>,
    pub buffers: &'a mut Buffers,
}

/// The `owned` words that a group needs.
pub const fn owned_words(group: &GroupLayout) -> u64 {
    (group.end() - group.data_start()).div_ceil(64)
}

/// The largest group of a volume in each part: journal and `owned` words.
pub fn needs(choice: &HeaderChoice) -> (Reservation, u64) {
    let decoded = choice.decoded();
    let contexts = || (1..=decoded.header.groups).filter_map(|id| Context::new(decoded, id));
    let words = contexts().map(|c| owned_words(&c.group)).max();
    let empty = Reservation {
        pages: 0,
        records: 0,
        damage: 0,
    };
    // Every group has the same ring.
    let journal = contexts().next();
    (
        journal.map_or(empty, |c| Reservation::for_group(&c)),
        words.unwrap_or(0),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Also compare each written block of each file with its digest. A volume without digests
    /// has nothing to compare, and no block is read for it. [`Contents`] says how far this went.
    pub data: bool,
    /// How many findings of one [`Code`] in one group reach the sink. The rest
    /// is counted.
    pub shown: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            data: false,
            shown: 8,
        }
    }
}

/// What a finding means for the volume, from the least to the most serious. The
/// worst class decides the status, so a broken rule outranks a shortage of memory,
/// and a shortage outranks everything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Allowed, and worth to know.
    Note,
    /// A redundant or derived block is wrong, and nothing is lost.
    Degraded,
    /// The volume uses something that this code does not know.
    Unsupported,
    /// A part could not be judged. Another finding gives the reason. It belongs to
    /// the same group, or it is an unknown feature of the volume.
    Unchecked,
    /// The memory did not suffice, so a part was not judged.
    ResourceLimit,
    /// A rule is broken.
    Corrupt,
}

macro_rules! codes {
    ($($(#[$doc:meta])* $code:ident $name:literal $class:ident,)*) => {
        /// The rule that a finding breaks. `doc/format2-fsck.md` maps each one
        /// to its test.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(u8)]
        pub enum Code { $($(#[$doc])* $code,)* }

        impl Code {
            pub const ALL: [Self; [$($name),*].len()] = [$(Self::$code),*];

            /// The stable name in reports.
            pub const fn name(self) -> &'static str {
                match self { $(Self::$code => $name,)* }
            }

            pub const fn class(self) -> Class {
                match self { $(Self::$code => Class::$class,)* }
            }
        }
    };
}

codes! {
    /// One header copy cannot be used.
    HeaderCopy "header_copy" Degraded,
    /// Read-only compatible features that this code does not know.
    Features "features" Unsupported,
    /// A copy of the selected tail is lost. Recovery restores it.
    TailCopy "tail_copy" Degraded,
    /// Another tail block is neither valid nor blank.
    TailBlock "tail_block" Degraded,
    /// Recovery refuses this group.
    Journal "journal" Corrupt,
    /// The ring names a hybrid image, which is disabled.
    Hybrid "hybrid" Unsupported,
    /// A data block of an accepted transaction fails its digest.
    JournalData "journal_data" Corrupt,
    /// The publication count or the epoch has no next value.
    Counters "counters" Corrupt,
    /// The anchor fails its checks.
    Anchor "anchor" Corrupt,
    /// A tree block fails its checks, alone or against its parent.
    Tree "tree" Corrupt,
    /// Inode 1 is missing.
    Root "root" Corrupt,
    /// An inode number is not below the anchor's next number.
    NextInode "next_inode" Corrupt,
    /// The anchor counts another number of inodes.
    InodeCount "inode_count" Corrupt,
    /// The anchor counts another number of directories.
    DirectoryCount "directory_count" Corrupt,
    /// An inode charges another number of blocks than it owns.
    BlockCount "block_count" Corrupt,
    /// A directory's size is not that of its tree.
    DirectorySize "directory_size" Corrupt,
    /// A device number that Linux cannot use.
    DeviceNumber "device_number" Corrupt,
    /// Two mapping items of a file cover one logical block.
    Overlap "overlap" Corrupt,
    /// An entry's key does not follow from its name.
    EntryKey "entry_key" Corrupt,
    /// A directory has a name twice.
    DuplicateName "duplicate_name" Corrupt,
    /// An entry names an inode that does not exist.
    EntryTarget "entry_target" Corrupt,
    /// An entry's type is not that of its inode.
    EntryType "entry_type" Corrupt,
    /// A directory names another parent than the one that holds its entry.
    Parent "parent" Corrupt,
    /// A directory has more than one entry, or the root has one.
    DirectoryNames "directory_names" Corrupt,
    /// The link count is not the number of links found.
    LinkCount "link_count" Corrupt,
    /// Directories that contain each other.
    Cycle "cycle" Corrupt,
    /// A directory without a way to the root.
    Unreachable "unreachable" Corrupt,
    /// An orphan record without an inode.
    OrphanInode "orphan_inode" Corrupt,
    /// An inode without links and without an orphan record.
    OrphanMissing "orphan_missing" Corrupt,
    /// The kind of an orphan record contradicts its inode.
    OrphanKind "orphan_kind" Corrupt,
    /// The cursor of a truncate contradicts the size or the mappings.
    OrphanCursor "orphan_cursor" Corrupt,
    /// A directory without links still has entries.
    RemovedDirectory "removed_directory" Corrupt,
    /// Blocks with two owners.
    DoubleUse "double_use" Corrupt,
    /// Blocks that the bitmap calls used and nothing owns.
    Leak "leak" Corrupt,
    /// Blocks in use that the bitmap calls free.
    MarkedFree "marked_free" Corrupt,
    /// A bitmap block fails its checks.
    Bitmap "bitmap" Corrupt,
    /// A summary block fails its checks. It is derived from the bitmap.
    SummaryBlock "summary_block" Degraded,
    /// A summary entry differs from its bitmap block.
    SummaryEntry "summary_entry" Degraded,
    /// The anchor's advisory count of free blocks is not that of the bitmap. It
    /// may be behind, because an allocation does not log the anchor.
    FreeCount "free_count" Note,
    /// The tail says that summaries and free count are exact, and they are not.
    CleanFlag "clean_flag" Degraded,
    /// A file block fails its digest.
    Digest "digest" Corrupt,
    /// A part of the group that could not be judged.
    Unchecked "unchecked" Unchecked,
    /// A part of the group for which the memory did not suffice.
    Resource "resource" ResourceLimit,
}

const CODES: usize = Code::ALL.len();

/// A part of a group that a check could not judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Everything but the journal.
    Group,
    /// What follows from the inodes: counts, targets, links and orphans.
    Inodes,
    /// Names and links, because a directory is incomplete.
    Links,
    /// Which used blocks have no owner.
    Leaks,
    /// The number of free blocks.
    FreeCount,
    /// Trees after more bad references than the group has blocks.
    Trees,
    /// Owners after twice as many claims as the group has blocks.
    Owners,
}

/// The memory that ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortage {
    Journal(ResourceError),
    /// `owned` words or `inodes` slots, and how many are needed at least.
    Owned {
        needed: u64,
    },
    Inodes {
        needed: u64,
    },
}

/// What was found, in the terms of its rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    None,
    /// The failed check of a codec.
    Error(Error),
    Header(HeaderDamage),
    Refusal(Refusal),
    /// The stored value and the one that the rest of the group gives.
    Count {
        stored: u64,
        found: u64,
    },
    /// A run of blocks that starts at the finding's block.
    Blocks(u64),
    /// The entry of the finding's directory that has this key, and its target.
    Entry {
        key: u64,
        target: u64,
    },
    Data(Damage),
    /// The file block whose digest differs, and both digests.
    Digest {
        logical: u64,
        error: Error,
    },
    /// Feature bits.
    Bits(u64),
    Part(Part),
    Shortage(Shortage),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finding {
    pub code: Code,
    pub group: Option<u32>,
    pub block: Option<u64>,
    pub inode: Option<u64>,
    pub detail: Detail,
}

/// Receives the results as the check goes on. If a read fails, what came before stays
/// true, and [`check`] returns the error.
pub trait Sink {
    fn finding(&mut self, finding: &Finding);
    /// After the last finding of a group. What it could not judge is among them as
    /// [`Code::Unchecked`]. A group in which a read failed gets no such call, only the
    /// findings before that read.
    fn group(&mut self, report: &GroupReport);
}

/// Findings by code, those that were not shown included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts([u64; CODES]);

impl Counts {
    const ZERO: Self = Self([0; CODES]);

    pub const fn of(&self, code: Code) -> u64 {
        self.0[code as usize]
    }

    /// Every code with findings.
    pub fn iter(&self) -> impl Iterator<Item = (Code, u64)> + '_ {
        Code::ALL
            .into_iter()
            .map(|c| (c, self.of(c)))
            .filter(|(_, n)| *n != 0)
    }

    /// The worst class.
    pub fn class(&self) -> Option<Class> {
        self.iter().map(|(code, _)| code.class()).max()
    }
}

/// The outcome of a volume or a group. Every value but the first is a reason
/// not to call it clean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Clean,
    /// Only redundant or derived blocks are wrong.
    Degraded,
    /// Recovery has transactions to install or to discard.
    ReplayRequired,
    ReplayRequiredDegraded,
    Unsupported,
    /// Memory did not suffice, and no rule was found broken before that.
    ResourceLimit,
    /// A rule is broken. A part may be unchecked for lack of memory too.
    Corrupt,
}

impl Status {
    fn of(counts: &Counts, replay: bool) -> Self {
        match (counts.class(), replay) {
            (Some(Class::Corrupt), _) => Self::Corrupt,
            (Some(Class::ResourceLimit), _) => Self::ResourceLimit,
            // A part without a verdict, and no broken rule and no shortage to explain
            // it: the volume has a feature that this code does not know.
            (Some(Class::Unchecked | Class::Unsupported), _) => Self::Unsupported,
            (Some(Class::Degraded), true) => Self::ReplayRequiredDegraded,
            (Some(Class::Degraded), false) => Self::Degraded,
            (Some(Class::Note) | None, true) => Self::ReplayRequired,
            (Some(Class::Note) | None, false) => Self::Clean,
        }
    }
}

/// What the check saw in one group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupReport {
    pub group: GroupLayout,
    /// The four tail blocks in address order, and the selected tail.
    pub tails: [SlotState; 4],
    pub tail: Option<Tail>,
    /// The newest sequence that recovery would keep.
    pub newest: u64,
    /// Live transactions and their images.
    pub transactions: u64,
    pub images: u64,
    /// The newest transaction, if recovery would discard it, and why.
    pub discarded: Option<(u64, DiscardCause)>,
    pub inodes: u64,
    pub directories: u64,
    pub files: u64,
    pub entries: u64,
    pub orphans: u64,
    /// Mapping items, blocks of file data and blocks of trees.
    pub items: u64,
    pub data_blocks: u64,
    pub tree_blocks: u64,
    /// Free blocks by the bitmap.
    pub free_blocks: u64,
    /// Written blocks among the file data. Only these can have a digest.
    pub written: u64,
    /// Data blocks whose digest was compared.
    pub digests: u64,
    /// Device reads: the journal, metadata and file data.
    pub reads: u64,
    pub counts: Counts,
}

impl GroupReport {
    pub(crate) const fn new(group: GroupLayout) -> Self {
        Self {
            group,
            tails: [SlotState::Blank; 4],
            tail: None,
            newest: 0,
            transactions: 0,
            images: 0,
            discarded: None,
            inodes: 0,
            directories: 0,
            files: 0,
            entries: 0,
            orphans: 0,
            items: 0,
            data_blocks: 0,
            tree_blocks: 0,
            free_blocks: 0,
            written: 0,
            digests: 0,
            reads: 0,
            counts: Counts::ZERO,
        }
    }

    /// Whether recovery would change more than its tail.
    pub const fn replay(&self) -> bool {
        self.transactions != 0 || self.discarded.is_some()
    }

    pub fn status(&self) -> Status {
        Status::of(&self.counts, self.replay())
    }

    /// Whether every written block that this group has was compared with its digest. A
    /// hidden mapping can have more blocks than those that were found.
    pub const fn compared_all(&self) -> bool {
        self.digests == self.written && self.counts.of(Code::Unchecked) == 0
    }
}

/// How far the optional pass over the mapped blocks of all files came, see [`Options::data`].
/// It is no part of [`Status`]: a volume without digests can be clean, and its contents are
/// still unverified.
///
/// The scan of the journal is another matter. In every check it verifies the blocks that
/// accepted one-flush transactions have written, as recovery does, and reports them as
/// [`Code::JournalData`]. Such a block counts neither here nor in [`Report::digests`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contents {
    /// The pass was not asked for. The mappings were checked, and no block for them was read.
    NotRequested,
    /// The volume has no digests, so nothing can tell a wrong block from a right one. The
    /// pass reads no block.
    NoDigests,
    /// A part of the files could not be reached. Findings name it.
    Incomplete,
    /// Every written block that a file maps was read and compared. Findings name those
    /// that differ.
    Complete,
}

/// The whole volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub groups: u32,
    /// Groups with something to install or to discard.
    pub pending: u32,
    /// Findings that the sink did not get.
    pub omitted: u64,
    pub contents: Contents,
    /// Written file blocks, and those whose digest was compared.
    pub written: u64,
    pub digests: u64,
    pub counts: Counts,
}

impl Report {
    pub fn status(&self) -> Status {
        Status::of(&self.counts, self.pending != 0)
    }
}

/// A device read failed. The check ended there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadError<E> {
    pub group: u32,
    pub block: u64,
    pub error: E,
}

/// Counts findings and passes on the first ones of each code and group.
struct Tally<'s> {
    sink: &'s mut dyn Sink,
    shown: u64,
    group: Option<u32>,
    counts: Counts,
    total: Counts,
    omitted: u64,
}

impl Tally<'_> {
    fn add(&mut self, code: Code, block: Option<u64>, inode: Option<u64>, detail: Detail) {
        let i = code as usize;
        self.counts.0[i] += 1;
        self.total.0[i] += 1;
        if self.counts.0[i] > self.shown {
            self.omitted += 1;
            return;
        }
        self.sink.finding(&Finding {
            code,
            group: self.group,
            block,
            inode,
            detail,
        });
    }
}

/// Whether a volume whose header copies give no layout is unsupported or
/// damaged.
pub fn header_status(error: &CopiesError) -> Status {
    use super::error::Problem;
    match error {
        CopiesError::Invalid(Error {
            problem: Problem::Unsupported { .. } | Problem::Features { .. },
            ..
        })
        | CopiesError::OtherVersion { .. } => Status::Unsupported,
        _ => Status::Corrupt,
    }
}

/// Check every group of the volume that [`mkfs::open`] found. Reads only.
///
/// [`mkfs::open`]: super::mkfs::open
pub fn check<D: ReadBlocks, P: Pages + ?Sized>(
    device: &mut D,
    choice: &HeaderChoice,
    memory: &mut Memory<'_, P>,
    options: Options,
    sink: &mut dyn Sink,
) -> Result<Report, ReadError<D::Error>> {
    let mut tally = Tally {
        sink,
        shown: options.shown,
        group: None,
        counts: Counts::ZERO,
        total: Counts::ZERO,
        omitted: 0,
    };
    let decoded = choice.decoded();
    if let HeaderChoice::Degraded { copy, other, .. } = choice {
        let detail = Detail::Header(*other);
        tally.add(Code::HeaderCopy, Some(1 - *copy), None, detail);
    }
    if let Access::ReadOnly { unsupported } = decoded.access {
        tally.add(Code::Features, None, None, Detail::Bits(unsupported));
    }
    let groups = decoded.header.groups;
    let mut pending = 0;
    let (mut written, mut digests, mut complete) = (0, 0, true);
    for id in 1..=groups {
        let Some(context) = Context::new(decoded, id) else {
            continue;
        };
        tally.group = Some(id);
        tally.counts = Counts::ZERO;
        let mut report = GroupReport::new(context.group);
        // A read that failed ends the check, and nobody hears of a finished group.
        group::check(
            device,
            &context,
            memory,
            options.data,
            &mut tally,
            &mut report,
        )
        .map_err(|(block, error)| ReadError {
            group: id,
            block,
            error,
        })?;
        report.counts = tally.counts;
        pending += u32::from(report.replay());
        written += report.written;
        digests += report.digests;
        complete &= report.compared_all();
        tally.sink.group(&report);
    }
    let contents = match (options.data, decoded.header.features.integrity()) {
        (false, _) => Contents::NotRequested,
        (true, false) => Contents::NoDigests,
        (true, true) if complete => Contents::Complete,
        (true, true) => Contents::Incomplete,
    };
    Ok(Report {
        groups,
        pending,
        omitted: tally.omitted,
        contents,
        written,
        digests,
        counts: tally.total,
    })
}

/// Report a scan of the ring that failed: `Ok` if the group has no state to check,
/// or the block that could not be read.
fn refused<E>(error: ScanError<E>, tally: &mut Tally<'_>) -> Result<(), (u64, E)> {
    match error {
        ScanError::Read { block, error } => return Err((block, error)),
        ScanError::Resource(e) => {
            let detail = Detail::Shortage(Shortage::Journal(e));
            tally.add(Code::Resource, None, None, detail);
        }
        ScanError::Refused(refusal) => {
            let code = match refusal {
                Refusal::Hybrid { .. } => Code::Hybrid,
                _ => Code::Journal,
            };
            tally.add(code, None, None, Detail::Refusal(refusal));
        }
    }
    tally.add(Code::Unchecked, None, None, Detail::Part(Part::Group));
    Ok(())
}
