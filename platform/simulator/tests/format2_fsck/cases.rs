// SPDX-License-Identifier: GPL-2.0-only OR Apache-2.0
// Copyright 2026 Umut Deniz Balkan

//! Golden images with damage: one case or more for each rule of the checker. An edit
//! changes stored bytes and seals the block again, unless the seal is the damage.
//! Each case names all findings that follow, in their order.
//!
//! The simulator tests compare the findings of the core. The Linux tests write the
//! same images to files and compare what the two commands print, and the exit codes.

use crate::{
    grove::seal,
    pack::unpack,
    rig::{both, peek, poke, reseal, selected, sole_tail, store},
};
use astrafs_core::{
    Block,
    format2::{
        Context,
        anchor::Anchor,
        dir::entry_key,
        envelope::Generation,
        error::{Field, Structure},
        free::{Bitmap, Summary},
        fsck::{Code, Detail, Finding, Part, Status},
        inode::record_crc,
        journal::tail::{CLEAN, Tail},
        layout::TailSlot,
        mkfs,
    },
};
use astrafs_simulator::{Image, Simulator};
use std::{fs, path::PathBuf};

pub fn folder() -> PathBuf {
    PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../simulator/tests/golden"
    ))
}

/// The bytes of a golden image as they are stored in the repository.
pub fn golden(name: &str) -> Vec<u8> {
    unpack(&fs::read(folder().join(format!("{name}.gold"))).unwrap())
}

pub fn image_of(bytes: &[u8]) -> Image {
    let blocks = bytes.as_chunks::<4096>().0;
    let new = Simulator::new(blocks.len() as u64).unwrap().into_durable();
    let used = (0..).zip(blocks).filter(|(_, b)| **b != [0; 4096]);
    store(&new, &used.map(|(n, b)| (n, *b)).collect::<Vec<_>>())
}

/// What a finding has to say about its reason.
#[derive(Clone, Copy, Debug)]
pub enum Why {
    /// Exactly this detail.
    Is(Detail),
    /// A failed check of this field.
    Check(Structure, Field),
    Refusal(&'static str),
    Any,
}

#[derive(Clone, Copy, Debug)]
pub struct Want {
    pub code: Code,
    pub block: Option<u64>,
    pub inode: Option<u64>,
    pub why: Why,
}

impl Want {
    pub fn is(&self, f: &Finding) -> bool {
        let why = match (self.why, f.detail) {
            (Why::Is(detail), found) => detail == found,
            (Why::Check(structure, field), Detail::Error(e) | Detail::Digest { error: e, .. }) => {
                (e.structure, e.field) == (structure, field)
            }
            (Why::Refusal(name), Detail::Refusal(r)) => format!("{r:?}").starts_with(name),
            (Why::Any, _) => true,
            _ => false,
        };
        (self.code, self.block, self.inode) == (f.code, f.block, f.inode) && why
    }
}

fn want(
    code: Code,
    block: impl Into<Option<u64>>,
    inode: impl Into<Option<u64>>,
    why: Why,
) -> Want {
    Want {
        code,
        block: block.into(),
        inode: inode.into(),
        why,
    }
}

fn unchecked(part: Part) -> Want {
    want(Code::Unchecked, None, None, Why::Is(Detail::Part(part)))
}

const fn count(stored: u64, found: u64) -> Why {
    Why::Is(Detail::Count { stored, found })
}

const NONE: Why = Why::Is(Detail::None);

pub struct Case {
    pub name: &'static str,
    /// The golden image.
    pub base: &'static str,
    /// Whether the check reads file data.
    pub data: bool,
    pub status: Status,
    pub edit: fn(&mut Edit) -> Vec<Want>,
}

/// An image that is being damaged.
pub struct Edit {
    pub image: Image,
    pub ctx: Context,
}

pub type Line = (u64, u64, u8, Vec<u8>);

impl Edit {
    pub fn new(base: &str) -> Self {
        let image = image_of(&golden(base));
        let choice = mkfs::open(&mut Simulator::reopen(image.clone())).unwrap();
        let ctx = Context::new(choice.decoded(), 1).unwrap();
        Self { image, ctx }
    }

    fn poke(&mut self, block: u64, change: impl FnOnce(&mut Block)) {
        self.image = poke(&self.image, block, change);
    }

    /// Change a block and give it a good checksum.
    fn sealed(&mut self, block: u64, change: impl FnOnce(&mut Block)) {
        self.poke(block, |b| {
            change(b);
            seal(b);
        });
    }

    /// The only used block with this magic, level and owner for which `f` holds.
    fn find(&self, magic: &[u8; 8], level: u8, owner: u64, f: impl Fn(&Block) -> bool) -> u64 {
        let g = self.ctx.group;
        let mut all = (g.data_start()..g.end()).filter(|n| {
            if !self.used(*n) {
                return false;
            }
            let b = peek(&self.image, *n);
            b[..8] == *magic && b[36] == level && word(&b, 40) == owner && f(&b)
        });
        let first = all.next().unwrap();
        assert_eq!(all.next(), None, "{magic:?} of {owner}, first {first}");
        first
    }

    fn inode_leaf(&self, number: u64) -> u64 {
        self.find(b"AFS2INOD", 0, 0, |b| slot_of(b, 256, number).is_some())
    }

    /// Change the record of an inode. Returns its leaf.
    pub fn inode(&mut self, number: u64, change: impl FnOnce(&mut [u8; 256])) -> u64 {
        let leaf = self.inode_leaf(number);
        self.sealed(leaf, |b| {
            let at = 64 + 256 * slot_of(b, 256, number).unwrap();
            let record: &mut [u8; 256] = (&mut b[at..at + 256]).try_into().unwrap();
            change(record);
            let crc = record_crc(record);
            record[252..].copy_from_slice(&crc.to_le_bytes());
        });
        leaf
    }

    fn orphan(&mut self, number: u64, change: impl FnOnce(&mut [u8])) -> u64 {
        let leaf = self.find(b"AFS2ORPH", 0, 0, |b| slot_of(b, 32, number).is_some());
        self.sealed(leaf, |b| {
            let at = 64 + 32 * slot_of(b, 32, number).unwrap();
            change(&mut b[at..at + 32]);
        });
        leaf
    }

    /// Write the only leaf of a directory anew. Returns the leaf.
    pub fn names(&mut self, dir: u64, change: impl FnOnce(&mut Vec<Line>)) -> u64 {
        let leaf = self.find(b"AFS2DIRT", 0, dir, |_| true);
        self.names_in(leaf, change)
    }

    fn names_in(&mut self, leaf: u64, change: impl FnOnce(&mut Vec<Line>)) -> u64 {
        self.sealed(leaf, |b| {
            let mut lines: Vec<Line> = (0..half(b, 38))
                .map(|i| {
                    let from = half(b, 64 + 12 * i + 8);
                    let length = usize::from(b[from + 9]);
                    let name = b[from + 10..from + 10 + length].to_vec();
                    (word(b, 64 + 12 * i), word(b, from), b[from + 8], name)
                })
                .collect();
            change(&mut lines);
            lines.sort();
            b[64..].fill(0);
            b[38..40].copy_from_slice(&(lines.len() as u16).to_le_bytes());
            let mut end = 4092;
            for (i, (key, inode, kind, name)) in lines.iter().enumerate() {
                end -= 10 + name.len();
                b[end..end + 8].copy_from_slice(&inode.to_le_bytes());
                b[end + 8] = *kind;
                b[end + 9] = name.len() as u8;
                b[end + 10..end + 10 + name.len()].copy_from_slice(name);
                let slot = 64 + 12 * i;
                b[slot..slot + 8].copy_from_slice(&key.to_le_bytes());
                b[slot + 8..slot + 10].copy_from_slice(&(end as u16).to_le_bytes());
                b[slot + 10..slot + 12].copy_from_slice(&(10 + name.len() as u16).to_le_bytes());
            }
        });
        leaf
    }

    fn key(&self, name: &str) -> u64 {
        entry_key(&self.ctx.hash_key, name.as_bytes(), 0).unwrap()
    }

    fn line(&self, inode: u64, kind: u8, name: &str) -> Line {
        (self.key(name), inode, kind, name.into())
    }

    pub fn anchor(&mut self, change: impl FnOnce(&mut Anchor)) -> u64 {
        let ctx = self.ctx;
        let home = ctx.group.start();
        self.poke(home, |b| {
            let newest = Generation::AtMost(u64::MAX);
            let mut anchor = Anchor::decode(b, newest, &ctx).unwrap();
            change(&mut anchor);
            let generation = word(b, 48);
            anchor.encode(generation, &ctx, b).unwrap();
        });
        home
    }

    /// Set or clear bits of the first bitmap block, with its summary.
    fn bits(&mut self, blocks: core::ops::Range<u64>, used: bool) {
        let g = self.ctx.group;
        self.sealed(g.bitmap_start(), |b| {
            for i in blocks.start - g.start()..blocks.end - g.start() {
                let byte = &mut b[64 + i as usize / 8];
                let bit = 1 << (i % 8);
                assert_eq!(*byte & bit != 0, !used);
                *byte ^= bit;
            }
        });
        let page = peek(&self.image, g.bitmap_start());
        let newest = Generation::AtMost(u64::MAX);
        let bitmap = Bitmap::decode(&page, g.bitmap_start(), newest, &self.ctx).unwrap();
        let ctx = self.ctx;
        self.poke(g.summary_start(), |b| {
            let generation = word(b, 48);
            Summary::encode(0, &[bitmap.summary()], generation, &ctx, b).unwrap();
        });
    }

    fn used(&self, block: u64) -> bool {
        let g = self.ctx.group;
        let bitmap = peek(&self.image, g.bitmap_start());
        let i = block - g.start();
        bitmap[64 + (i / 8) as usize] >> (i % 8) & 1 == 1
    }

    /// The first of eight free blocks.
    fn free_run(&self) -> u64 {
        let g = self.ctx.group;
        let run = |n: &u64| (*n..n + 8).all(|n| n < g.end() && !self.used(n));
        (g.data_start()..g.end()).find(run).unwrap()
    }

    /// The descriptors of the live transactions, by position.
    pub fn live(&self) -> Vec<u64> {
        let tail = selected(&self.image, &self.ctx);
        let mut at = tail.next;
        let mut all = Vec::new();
        for sequence in tail.c + 1.. {
            let b = peek(&self.image, at);
            if &b[..8] != b"AFS2JDSC" || word(&b, 48) != sequence {
                break;
            }
            all.push(at);
            at += 1 + half(&b, 38) as u64;
        }
        all
    }

    fn tail(&mut self, change: impl FnOnce(&mut Tail)) {
        let mut tail = selected(&self.image, &self.ctx);
        change(&mut tail);
        let mut block = [0; 4096];
        tail.encode(&self.ctx, &mut block).unwrap();
        self.image = store(&self.image, &both(&self.ctx, tail.slot(), block));
    }

    fn tail_blocks(&self) -> [[u64; 2]; 2] {
        let slot = selected(&self.image, &self.ctx).slot();
        let other = match slot {
            TailSlot::A => TailSlot::B,
            _ => TailSlot::A,
        };
        [slot, other].map(|s| s.copies().map(|s| self.ctx.group.tail_address(s)))
    }
}

pub fn word(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

fn half(b: &[u8], at: usize) -> usize {
    u16::from_le_bytes([b[at], b[at + 1]]).into()
}

fn slot_of(b: &Block, stride: usize, number: u64) -> Option<usize> {
    (0..half(b, 38)).find(|i| word(b, 64 + stride * i) == number)
}

fn put(b: &mut [u8], at: usize, value: u64) {
    b[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn add(b: &mut [u8], at: usize, more: u64) {
    put(b, at, word(b, at).wrapping_add(more));
}

use Status::{Clean, Corrupt, Degraded, ReplayRequired, ReplayRequiredDegraded, Unsupported};

const fn case(
    name: &'static str,
    base: &'static str,
    status: Status,
    edit: fn(&mut Edit) -> Vec<Want>,
) -> Case {
    Case {
        name,
        base,
        data: false,
        status,
        edit,
    }
}

const fn with_data(mut case: Case) -> Case {
    case.data = true;
    case
}

pub fn cases() -> Vec<Case> {
    let mut all = journal();
    all.extend(trees());
    all.extend(names());
    all.extend(space());
    all.extend(symlinks());
    all
}

/// Inodes 2 and 3 have short targets, 4 to 7 long ones, and 7 is an orphan.
fn symlinks() -> Vec<Case> {
    const ITEM: usize = 136 + 8;
    /// A record that the inode codec refuses. Nothing below its leaf is known then.
    fn refused(
        e: &mut Edit,
        number: u64,
        at: (Structure, Field),
        f: fn(&mut [u8; 256]),
    ) -> Vec<Want> {
        let leaf = e.inode(number, f);
        vec![
            want(Code::Tree, leaf, None, Why::Check(at.0, at.1)),
            unchecked(Part::Inodes),
            unchecked(Part::Leaks),
        ]
    }
    const RECORD: Structure = Structure::InodeRecord;
    const FORK: Structure = Structure::DataFork;
    vec![
        case("short target: size", "symlinks", Corrupt, |e| {
            refused(e, 2, (FORK, Field::DataForkBytes), |r| put(r, 40, 2))
        }),
        case(
            "long target: size of a short one",
            "symlinks",
            Corrupt,
            |e| refused(e, 4, (FORK, Field::Size), |r| put(r, 40, 112)),
        ),
        case("long target: too long", "symlinks", Corrupt, |e| {
            refused(e, 5, (RECORD, Field::Size), |r| put(r, 40, 4096))
        }),
        case("empty target", "symlinks", Corrupt, |e| {
            refused(e, 2, (RECORD, Field::Size), |r| {
                put(r, 40, 0);
                r[122] = 0;
                r[136] = 0;
            })
        }),
        case("long target: no block", "symlinks", Corrupt, |e| {
            refused(e, 4, (FORK, Field::DataForkBytes), |r| {
                r[122..124].fill(0);
                r[136..248].fill(0);
            })
        }),
        case(
            "long target: another place in the file",
            "symlinks",
            Corrupt,
            |e| refused(e, 4, (FORK, Field::Item), |r| put(r, 136, 1)),
        ),
        case("type of a symlink's entry", "symlinks", Corrupt, |e| {
            let key = e.key("to-112");
            let leaf = e.names(1, |l| l.iter_mut().find(|l| l.1 == 3).unwrap().2 = 8);
            let why = Why::Is(Detail::Entry { key, target: 3 });
            vec![want(Code::EntryType, leaf, 1, why)]
        }),
        case("link count of a symlink", "symlinks", Corrupt, |e| {
            e.inode(6, |r| r[20] = 1);
            vec![want(Code::LinkCount, None, 6, count(1, 2))]
        }),
        case("long target: block count", "symlinks", Corrupt, |e| {
            let leaf = e.inode(5, |r| put(r, 48, 0));
            vec![want(Code::BlockCount, leaf, 5, count(0, 1))]
        }),
        case("two symlinks in one block", "symlinks", Corrupt, |e| {
            let (mut from, mut old) = (0, 0);
            e.inode(4, |r| from = word(r, ITEM));
            e.inode(5, |r| {
                old = word(r, ITEM);
                put(r, ITEM, from);
            });
            vec![
                want(Code::DoubleUse, from, 5, Why::Is(Detail::Blocks(1))),
                want(Code::Leak, old, None, Why::Is(Detail::Blocks(1))),
            ]
        }),
        case("long target: marked free", "symlinks", Corrupt, |e| {
            let mut at = 0;
            e.inode(4, |r| at = word(r, ITEM));
            e.bits(at..at + 1, false);
            vec![want(Code::MarkedFree, at, None, Why::Is(Detail::Blocks(1)))]
        }),
        with_data(case("bytes of a long target", "symlinks", Corrupt, |e| {
            let mut at = 0;
            e.inode(5, |r| at = word(r, ITEM));
            e.poke(at, |b| b[4000] ^= 1);
            let why = Why::Check(Structure::DataDigest, Field::Digest);
            vec![want(Code::Digest, at, 5, why)]
        })),
    ]
}

/// The header, the tails and the ring.
fn journal() -> Vec<Case> {
    vec![
        case("header copy", "fresh", Degraded, |e| {
            e.poke(1, |b| b[200] ^= 1);
            vec![want(Code::HeaderCopy, 1, None, Why::Any)]
        }),
        case("read-only feature", "fresh", Unsupported, |e| {
            for copy in [0, 1] {
                e.poke(copy, |b| {
                    b[60] |= 1;
                    reseal(b);
                });
            }
            vec![
                want(Code::Features, None, None, Why::Is(Detail::Bits(1 << 32))),
                unchecked(Part::Leaks),
            ]
        }),
        case("lost tail copy", "filled-plain", Degraded, |e| {
            let mirror = e.tail_blocks()[0][1];
            e.poke(mirror, |b| b.fill(0));
            vec![want(Code::TailCopy, mirror, None, NONE)]
        }),
        case(
            "bad tail copy and work",
            "pending-plain",
            ReplayRequiredDegraded,
            |e| {
                let primary = e.tail_blocks()[0][0];
                e.poke(primary, |b| b[70] ^= 1);
                let why = Why::Check(Structure::Envelope, Field::Checksum);
                vec![want(Code::TailCopy, primary, None, why)]
            },
        ),
        case("bad older tails", "filled-plain", Degraded, |e| {
            let [a, b] = e.tail_blocks()[1];
            e.poke(a, |b| b[4000] ^= 1);
            e.poke(b, |b| b.fill(0));
            let why = Why::Check(Structure::Envelope, Field::Checksum);
            vec![
                want(Code::TailBlock, a, None, why),
                want(Code::TailBlock, b, None, NONE),
            ]
        }),
        case("no tail", "filled-plain", Corrupt, |e| {
            for block in e.tail_blocks().into_iter().flatten() {
                e.poke(block, |b| b.fill(0));
            }
            vec![
                want(Code::Journal, None, None, Why::Refusal("Unformatted")),
                unchecked(Part::Group),
            ]
        }),
        case("tail copies differ", "filled-plain", Corrupt, |e| {
            let mirror = e.tail_blocks()[0][1];
            e.sealed(mirror, |b| b[48] ^= 1);
            vec![
                want(Code::Journal, None, None, Why::Refusal("TailCopies")),
                unchecked(Part::Group),
            ]
        }),
        case("tails that do not follow", "filled-plain", Corrupt, |e| {
            e.tail(|t| t.c += 1);
            vec![
                want(
                    Code::Journal,
                    None,
                    None,
                    Why::Refusal("ContradictoryTails"),
                ),
                unchecked(Part::Group),
            ]
        }),
        case("lost descriptor", "pending-plain", Corrupt, |e| {
            let second = e.live()[1];
            e.poke(second, |b| b[9] ^= 1);
            vec![
                want(Code::Journal, None, None, Why::Refusal("GapEvidence")),
                unchecked(Part::Group),
            ]
        }),
        case(
            "lost image that others follow",
            "pending-digests",
            Corrupt,
            |e| {
                let second = e.live()[1];
                e.poke(second + 1, |b| b[900] ^= 1);
                vec![
                    want(Code::Journal, None, None, Why::Refusal("FollowedImage")),
                    unchecked(Part::Group),
                ]
            },
        ),
        case(
            "newest transaction lost",
            "pending-plain",
            ReplayRequired,
            |e| {
                let newest = *e.live().last().unwrap();
                e.poke(newest + 1, |b| b[900] ^= 1);
                Vec::new()
            },
        ),
        case("hybrid image", "pending-digests", Unsupported, |e| {
            let ctx = e.ctx;
            let first = e.live()[0];
            e.poke(first, |b| *b = hybrid(b, &ctx));
            vec![
                want(Code::Hybrid, None, None, Why::Refusal("Hybrid")),
                unchecked(Part::Group),
            ]
        }),
        case("committed data lost", "pending-data-check", Corrupt, |e| {
            // The third transaction writes "golden block 100", and the fourth follows.
            let g = e.ctx.group;
            let is = |n: &u64| peek(&e.image, *n).starts_with(b"AstraFS golden block 100\n");
            let block = (g.data_start()..g.end()).find(is).unwrap();
            e.poke(block, |b| b[0] ^= 1);
            vec![want(Code::JournalData, block, 5, Why::Any)]
        }),
        case("last epoch", "fresh", Corrupt, |e| {
            let tail = Tail {
                epoch: u64::MAX,
                ..selected(&e.image, &e.ctx)
            };
            e.image = sole_tail(&e.image, &e.ctx, &tail);
            let why = Why::Check(Structure::Tail, Field::Epoch);
            vec![want(Code::Counters, None, None, why)]
        }),
        case("clean flag", "filled-plain", Degraded, |e| {
            e.tail(|t| t.flags = CLEAN);
            e.anchor(|a| a.free_blocks -= 1);
            vec![want(Code::CleanFlag, None, None, NONE)]
        }),
        case("free count behind", "filled-plain", Clean, |e| {
            e.anchor(|a| a.free_blocks -= 7);
            Vec::new()
        }),
    ]
}

/// The descriptor with its first image as a hybrid one.
fn hybrid(block: &Block, ctx: &Context) -> Block {
    use astrafs_core::format2::journal::descriptor::{Descriptor, Kind};
    let position = word(block, 8);
    let d = Descriptor::decode(block, position, Generation::AtMost(u64::MAX), ctx).unwrap();
    let header = d.header();
    let mut entries: Vec<_> = (0..d.len()).map(|i| d.entry(i).unwrap()).collect();
    entries[0].kind = Kind::Data;
    entries[0].home = ctx.group.data_start() + 9;
    let mut out = [0; 4096];
    Descriptor::encode(&header, &entries, ctx, &mut out).unwrap();
    out
}

/// The anchor, tree blocks and inode records.
fn trees() -> Vec<Case> {
    vec![
        case("anchor", "filled-plain", Corrupt, |e| {
            let home = e.ctx.group.start();
            e.poke(home, |b| b[300] ^= 1);
            let why = Why::Check(Structure::Envelope, Field::Checksum);
            vec![want(Code::Anchor, home, None, why), unchecked(Part::Group)]
        }),
        case("anchor fields", "filled-plain", Corrupt, |e| {
            let home = e.ctx.group.start();
            e.sealed(home, |b| b[72] = 9);
            let why = Why::Check(Structure::Anchor, Field::InodeRootLevel);
            vec![want(Code::Anchor, home, None, why), unchecked(Part::Group)]
        }),
        case("inode leaf", "filled-plain", Corrupt, |e| {
            // Files 16 to 31 or so. Nothing but this leaf knows them.
            let leaf = e.inode_leaf(31);
            e.poke(leaf, |b| b[64] ^= 1);
            let why = Why::Check(Structure::Envelope, Field::Checksum);
            vec![
                want(Code::Tree, leaf, None, why),
                unchecked(Part::Inodes),
                unchecked(Part::Leaks),
            ]
        }),
        case("inode record", "filled-plain", Corrupt, |e| {
            let leaf = e.inode_leaf(31);
            e.sealed(leaf, |b| {
                let at = 64 + 256 * slot_of(b, 256, 31).unwrap();
                b[at + 252] ^= 1;
            });
            let why = Why::Check(Structure::InodeRecord, Field::RecordChecksum);
            vec![
                want(Code::Tree, leaf, None, why),
                unchecked(Part::Inodes),
                unchecked(Part::Leaks),
            ]
        }),
        case("height", "filled-plain", Corrupt, |e| {
            let root = e.find(b"AFS2INOD", 1, 0, |_| true);
            e.anchor(|a| a.inode_root_level = 2);
            let why = Why::Check(Structure::Envelope, Field::Level);
            vec![
                want(Code::Tree, root, None, why),
                unchecked(Part::Inodes),
                unchecked(Part::Leaks),
            ]
        }),
        case("directory leaf", "filled-plain", Corrupt, |e| {
            let leaf = e.names(7, |_| ());
            e.poke(leaf, |b| b[4000] ^= 1);
            let why = Why::Check(Structure::Envelope, Field::Checksum);
            vec![
                want(Code::Tree, leaf, 7, why),
                unchecked(Part::Links),
                unchecked(Part::Leaks),
            ]
        }),
        case("owner of a tree", "filled-plain", Corrupt, |e| {
            let leaf = e.names(7, |_| ());
            e.sealed(leaf, |b| put(b, 40, 6));
            let why = Why::Check(Structure::Envelope, Field::Owner);
            vec![
                want(Code::Tree, leaf, 7, why),
                unchecked(Part::Links),
                unchecked(Part::Leaks),
            ]
        }),
        case("future block", "filled-plain", Corrupt, |e| {
            let leaf = e.names(7, |_| ());
            e.sealed(leaf, |b| put(b, 48, 1 << 40));
            let why = Why::Check(Structure::Envelope, Field::Generation);
            vec![
                want(Code::Tree, leaf, 7, why),
                unchecked(Part::Links),
                unchecked(Part::Leaks),
            ]
        }),
        case("key range of a leaf", "sparse-trees", Corrupt, |e| {
            // Separator 12 becomes 40, above the first key 39 of its leaf.
            let root = e.find(b"AFS2EXTT", 2, 2, |_| true);
            let node = word(&peek(&e.image, root), 64 + 16 + 8);
            let leaf = word(&peek(&e.image, node), 64 + 8);
            e.sealed(root, |b| put(b, 64 + 16, 40));
            e.sealed(node, |b| put(b, 64, 40));
            let why = Why::Check(Structure::SlottedLeaf, Field::Key);
            vec![want(Code::Tree, leaf, 2, why), unchecked(Part::Leaks)]
        }),
        case("key range of a node", "sparse-trees", Corrupt, |e| {
            let root = e.find(b"AFS2EXTT", 2, 2, |_| true);
            let node = word(&peek(&e.image, root), 64 + 16 + 8);
            e.sealed(root, |b| put(b, 64 + 16, 13));
            let why = Why::Check(Structure::InternalNode, Field::Key);
            vec![want(Code::Tree, node, 2, why), unchecked(Part::Leaks)]
        }),
        case("a block is its own child", "sparse-trees", Corrupt, |e| {
            let root = e.find(b"AFS2EXTT", 2, 2, |_| true);
            e.sealed(root, |b| put(b, 64 + 8, root));
            let why = Why::Check(Structure::Envelope, Field::Level);
            vec![
                want(Code::DoubleUse, root, 2, Why::Is(Detail::Blocks(1))),
                want(Code::Tree, root, 2, why),
                unchecked(Part::Leaks),
            ]
        }),
        case("two ways to one child", "sparse-trees", Corrupt, |e| {
            let root = e.find(b"AFS2EXTT", 2, 2, |_| true);
            let first = word(&peek(&e.image, root), 64 + 8);
            e.sealed(root, |b| put(b, 64 + 16 + 8, first));
            let why = Why::Check(Structure::InternalNode, Field::Key);
            vec![
                want(Code::DoubleUse, first, 2, Why::Is(Detail::Blocks(1))),
                want(Code::Tree, first, 2, why),
                unchecked(Part::Leaks),
            ]
        }),
        case("no root directory", "fresh", Corrupt, |e| {
            let leaf = e.inode(1, |r| put(r, 0, 2));
            vec![
                want(Code::NextInode, leaf, 2, count(2, 2)),
                want(Code::Root, None, 1, NONE),
                want(Code::Unreachable, None, 2, NONE),
            ]
        }),
        case("inode count", "orphans", Corrupt, |e| {
            let start = e.anchor(|a| a.inodes = 4);
            vec![want(Code::InodeCount, start, None, count(4, 5))]
        }),
        case("directory count", "orphans", Corrupt, |e| {
            let start = e.anchor(|a| a.directories = 3);
            vec![want(Code::DirectoryCount, start, None, count(3, 2))]
        }),
        case("block count", "filled-plain", Corrupt, |e| {
            let leaf = e.inode(2, |r| add(r, 48, 1));
            vec![want(Code::BlockCount, leaf, 2, count(3, 2))]
        }),
        case("block count of a tree", "sparse-trees", Corrupt, |e| {
            let mut blocks = 0;
            let leaf = e.inode(2, |r| {
                blocks = word(r, 48);
                put(r, 48, 0);
            });
            vec![want(Code::BlockCount, leaf, 2, count(0, blocks))]
        }),
        case("directory size", "filled-plain", Corrupt, |e| {
            let leaf = e.inode(7, |r| add(r, 40, 4096));
            vec![want(Code::DirectorySize, leaf, 7, count(8192, 4096))]
        }),
        case("device number", "sparse-trees", Corrupt, |e| {
            let leaf = e.inode(7, |r| put(r, 112, 4096));
            let why = Why::Check(Structure::InodeRecord, Field::DeviceNumber);
            vec![want(Code::DeviceNumber, leaf, 7, why)]
        }),
        case("mappings overlap", "sparse-trees", Corrupt, |e| {
            // The second leaf starts at 39, where the last item of the first one ends.
            let leaf = e.find(b"AFS2EXTT", 0, 2, |b| word(b, 64) == 39);
            e.sealed(leaf, |b| put(b, 64, 38));
            let why = Why::Check(Structure::MappingItem, Field::Key);
            vec![want(Code::Overlap, leaf, 2, why)]
        }),
        case("mapping state", "sparse-trees", Corrupt, |e| {
            let leaf = e.find(b"AFS2EXTT", 0, 2, |b| word(b, 64) == 39);
            e.sealed(leaf, |b| {
                let from = half(b, 72);
                b[from + 12] = 3;
            });
            let why = Why::Check(Structure::MappingItem, Field::State);
            vec![want(Code::Tree, leaf, 2, why), unchecked(Part::Leaks)]
        }),
        case("mapping generation", "sparse-trees", Corrupt, |e| {
            let leaf = e.find(b"AFS2EXTT", 0, 2, |b| word(b, 64) == 39);
            e.sealed(leaf, |b| {
                let from = half(b, 72);
                put(b, from + 16, 2);
            });
            let why = Why::Check(Structure::MappingItem, Field::AllocationGeneration);
            vec![want(Code::Tree, leaf, 2, why), unchecked(Part::Leaks)]
        }),
    ]
}

/// Entries, links and orphans.
fn names() -> Vec<Case> {
    vec![
        case("key of a name", "sparse-trees", Corrupt, |e| {
            let leaf = e.names(3, |l| l[0].0 ^= 1 << 7);
            let why = Why::Check(Structure::DirEntry, Field::Key);
            vec![want(Code::EntryKey, leaf, 3, why)]
        }),
        case("position in a bucket", "sparse-trees", Clean, |e| {
            // Any position in the bucket is valid.
            e.names(3, |l| l[0].0 |= 0x7f);
            Vec::new()
        }),
        case("name twice", "filled-plain", Corrupt, |e| {
            let key = e.key("sparse") | 5;
            let leaf = e.names(1, |l| {
                let twin = l.iter_mut().find(|l| l.3 == b"sparse too").unwrap();
                (twin.0, twin.3) = (key, b"sparse".to_vec());
            });
            let why = Why::Is(Detail::Entry { key, target: 3 });
            vec![want(Code::DuplicateName, leaf, 1, why)]
        }),
        case("name of nothing", "filled-plain", Corrupt, |e| {
            let key = e.key("reserved");
            let leaf = e.names(1, |l| l.iter_mut().find(|l| l.1 == 4).unwrap().1 = 999);
            let why = Why::Is(Detail::Entry { key, target: 999 });
            vec![
                want(Code::EntryTarget, leaf, 1, why),
                want(Code::LinkCount, None, 4, count(1, 0)),
            ]
        }),
        case("type of an entry", "filled-plain", Corrupt, |e| {
            let key = e.key("reserved");
            let leaf = e.names(1, |l| l.iter_mut().find(|l| l.1 == 4).unwrap().2 = 10);
            let why = Why::Is(Detail::Entry { key, target: 4 });
            vec![want(Code::EntryType, leaf, 1, why)]
        }),
        case("parent", "sparse-trees", Corrupt, |e| {
            e.inode(4, |r| put(r, 112, 1));
            let leaf = e.names(3, |_| ());
            vec![want(Code::Parent, leaf, 4, count(1, 3))]
        }),
        case("directory with two names", "filled-plain", Corrupt, |e| {
            let more = e.line(7, 4, "again");
            let leaf = e.names(1, |l| l.push(more));
            vec![
                want(Code::Parent, leaf, 7, count(6, 1)),
                want(Code::LinkCount, None, 1, count(3, 4)),
                want(Code::DirectoryNames, None, 7, count(1, 2)),
            ]
        }),
        case("name of the root", "sparse-trees", Corrupt, |e| {
            let more = e.line(1, 4, "top");
            let leaf = e.names(3, |l| l.push(more));
            vec![
                want(Code::Parent, leaf, 1, count(1, 3)),
                want(Code::DirectoryNames, None, 1, count(0, 1)),
                want(Code::LinkCount, None, 3, count(3, 4)),
            ]
        }),
        case("link count", "filled-plain", Corrupt, |e| {
            e.inode(3, |r| r[20] = 4);
            vec![want(Code::LinkCount, None, 3, count(4, 3))]
        }),
        case("link count of a directory", "filled-plain", Corrupt, |e| {
            e.inode(1, |r| r[20] = 2);
            vec![want(Code::LinkCount, None, 1, count(2, 3))]
        }),
        case("cycle", "filled-plain", Corrupt, |e| {
            // Directory 6 moves from the root into its own child 7.
            let line = e.line(6, 4, "docs");
            e.names(1, |l| l.retain(|l| l.1 != 6));
            e.names(7, |l| l.push(line));
            e.inode(1, |r| r[20] = 2);
            e.inode(6, |r| put(r, 112, 7));
            e.inode(7, |r| r[20] = 3);
            vec![want(Code::Cycle, None, 6, NONE)]
        }),
        case("lost directory", "filled-plain", Corrupt, |e| {
            // Directory 7 hangs below 6. Only the top is reported.
            e.names(1, |l| l.retain(|l| l.1 != 6));
            e.inode(1, |r| r[20] = 2);
            vec![want(Code::Unreachable, None, 6, NONE)]
        }),
        case("orphan without an inode", "orphans", Corrupt, |e| {
            let leaf = e.orphan(5, |r| put(r, 0, 99));
            vec![
                want(Code::OrphanInode, leaf, 99, NONE),
                want(Code::OrphanMissing, None, 5, NONE),
            ]
        }),
        case("orphan without a record", "orphans", Corrupt, |e| {
            let leaf = e.find(b"AFS2ORPH", 0, 0, |_| true);
            e.sealed(leaf, |b| {
                b[38] -= 1;
                b[64 + 3 * 32..64 + 4 * 32].fill(0);
            });
            vec![want(Code::OrphanMissing, None, 5, NONE)]
        }),
        case("kind of an orphan", "orphans", Corrupt, |e| {
            let leaf = e.orphan(4, |r| (r[8], r[16]) = (2, 3));
            let why = Why::Check(Structure::OrphanLeaf, Field::OrphanKind);
            vec![want(Code::OrphanKind, leaf, 4, why)]
        }),
        case("truncate of a directory", "orphans", Corrupt, |e| {
            let leaf = e.orphan(5, |r| r[8] = 3);
            let why = Why::Check(Structure::OrphanLeaf, Field::OrphanKind);
            vec![want(Code::OrphanKind, leaf, 5, why)]
        }),
        case("cursor behind a mapping", "orphans", Corrupt, |e| {
            e.orphan(2, |r| add(r, 16, 100));
            let why = Why::Check(Structure::OrphanLeaf, Field::Cursor);
            vec![want(Code::OrphanCursor, None, 2, why)]
        }),
        case("cursor in the file", "orphans", Corrupt, |e| {
            e.orphan(2, |r| put(r, 16, 8));
            let why = Why::Check(Structure::OrphanLeaf, Field::Cursor);
            vec![want(Code::OrphanCursor, None, 2, why)]
        }),
        case(
            "removed directory with entries",
            "filled-plain",
            Corrupt,
            |e| {
                // Directory 7 has its last name removed and keeps an entry.
                let key = e.key("inner");
                let within = |b: &Block| (0..half(b, 38)).any(|i| word(b, 64 + 12 * i) == key);
                let leaf = e.find(b"AFS2DIRT", 0, 6, within);
                e.names_in(leaf, |l| l.retain(|l| l.0 != key));
                e.inode(6, |r| r[20] = 2);
                let leaf = e.inode(7, |r| r[20] = 0);
                vec![
                    want(Code::RemovedDirectory, leaf, 7, NONE),
                    want(Code::OrphanMissing, None, 7, NONE),
                ]
            },
        ),
    ]
}

/// Owners, bitmap, summaries and digests.
fn space() -> Vec<Case> {
    /// The first item in the record of a small file.
    const ITEM: usize = 136 + 8;
    vec![
        case("two owners", "filled-plain", Corrupt, |e| {
            let mut from = 0;
            e.inode(2, |r| from = word(r, ITEM));
            let mut old = 0;
            e.inode(3, |r| {
                old = word(r, ITEM);
                put(r, ITEM, from);
            });
            vec![
                want(Code::DoubleUse, from, 3, Why::Is(Detail::Blocks(1))),
                want(Code::Leak, old, None, Why::Is(Detail::Blocks(1))),
            ]
        }),
        case("leak", "filled-plain", Corrupt, |e| {
            let free = e.free_run();
            e.bits(free + 2..free + 5, true);
            vec![want(Code::Leak, free + 2, None, Why::Is(Detail::Blocks(3)))]
        }),
        case("used and marked free", "filled-digests", Corrupt, |e| {
            let mut at = 0;
            e.inode(2, |r| at = word(r, ITEM));
            e.bits(at..at + 2, false);
            vec![want(Code::MarkedFree, at, None, Why::Is(Detail::Blocks(2)))]
        }),
        case("bitmap", "filled-plain", Corrupt, |e| {
            let home = e.ctx.group.bitmap_start();
            e.poke(home, |b| b[3000] ^= 1);
            let why = Why::Check(Structure::Envelope, Field::Checksum);
            vec![
                want(Code::Bitmap, home, None, why),
                unchecked(Part::FreeCount),
            ]
        }),
        case("bitmap of fixed blocks", "filled-plain", Corrupt, |e| {
            let home = e.ctx.group.bitmap_start();
            e.sealed(home, |b| b[64] = 0xfe);
            let why = Why::Check(Structure::Bitmap, Field::Bits);
            vec![
                want(Code::Bitmap, home, None, why),
                unchecked(Part::FreeCount),
            ]
        }),
        case("summary block", "filled-plain", Degraded, |e| {
            let home = e.ctx.group.summary_start();
            e.poke(home, |b| b[64] ^= 1);
            let why = Why::Check(Structure::Envelope, Field::Checksum);
            vec![want(Code::SummaryBlock, home, None, why)]
        }),
        case("summary entry", "orphans", Degraded, |e| {
            let home = e.ctx.group.summary_start();
            e.sealed(home, |b| {
                b[64] -= 1;
                b[66] = 1;
                b[67] = 0;
            });
            let why = Why::Check(Structure::Summary, Field::FreeBlocks);
            vec![want(Code::SummaryEntry, home, None, why)]
        }),
        with_data(case("file data", "filled-digests", Corrupt, |e| {
            let mut at = 0;
            e.inode(2, |r| at = word(r, ITEM));
            e.poke(at + 1, |b| b[4095] ^= 1);
            let why = Why::Check(Structure::DataDigest, Field::Digest);
            vec![want(Code::Digest, at + 1, 2, why)]
        })),
        case("file data without --data", "filled-digests", Clean, |e| {
            let mut at = 0;
            e.inode(2, |r| at = word(r, ITEM));
            e.poke(at + 1, |b| b[4095] ^= 1);
            Vec::new()
        }),
    ]
}
