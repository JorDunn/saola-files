//! Random Moves and Copies of items from several folders, compared with a
//! model of the disk.
//!
//! The model holds the tree as nodes. A picked item is the node that its path
//! led to at the start, and the folders that really held it then. At its turn
//! it goes only if it is still there, in real folders and under its name. On a
//! server that doesn't say where a link leads, an item picked through one is
//! whatever its path leads to at its turn, unless something arrived on it.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque};

use super::*;

const PICKED_FROM: [&str; 3] = ["d", "p", "q"];
const NAMES: [&str; 3] = ["x", "y", "z"];

#[derive(Clone, Debug)]
enum Node {
    Folder(BTreeMap<String, usize>),
    File(String),
    Link(PathBuf),
}

/// What one run does. All of it, and every answer, follows from the seed.
#[derive(Clone, Copy, Debug)]
struct Run {
    seed: u64,
    places: Places,
    kind: OpKind,
    /// The server doesn't say where a link leads.
    blind: bool,
    /// Some answers are for all that follow.
    for_all: bool,
}

impl Run {
    fn new(seed: u64, dice: &mut Dice) -> Self {
        let places = [Places::OneDisk, Places::OneServer][(seed % 2) as usize];
        Run {
            seed,
            places,
            kind: match dice.roll(3) {
                0 => OpKind::Copy,
                _ => OpKind::Move,
            },
            blind: places == Places::OneServer && dice.roll(3) == 0,
            for_all: dice.roll(3) == 0,
        }
    }

    /// A number that depends on the seed and the place alone, so that the
    /// model and the engine are told the same whatever order they ask in.
    /// `at` is the real place.
    fn roll(&self, salt: u64, at: &Path, root: &Path, sides: usize) -> usize {
        let below = at.strip_prefix(root).unwrap().to_string_lossy();
        let start = below.bytes().fold(self.seed + salt, |sum, byte| {
            sum.wrapping_mul(31).wrapping_add(u64::from(byte))
        });
        Dice(start).roll(sides)
    }

    fn name_answer(&self, at: &Path, root: &Path) -> (ConflictChoice, bool) {
        let choice = match self.roll(0, at, root, 4) {
            0 => ConflictChoice::Skip,
            1 => ConflictChoice::RenameCopy,
            _ => ConflictChoice::Overwrite,
        };
        (choice, self.for_all && self.roll(1, at, root, 3) == 0)
    }

    fn link_answer(&self, at: &Path, root: &Path, merge: bool) -> (LinkChoice, bool) {
        let choice = match merge && self.roll(0, at, root, 2) == 0 {
            true => LinkChoice::Merge,
            false => LinkChoice::Overwrite,
        };
        (choice, self.for_all && self.roll(1, at, root, 3) == 0)
    }
}

/// One picked item as the model sees it.
struct Pick {
    /// Where it really was at the start; as it was spelled where that can't
    /// be told.
    path: PathBuf,
    /// What it is. `None` where the server can't say which.
    node: Option<usize>,
}

struct Model {
    root: PathBuf,
    nodes: Vec<Node>,
    run: Run,
    /// Where something was put, for the picks that are only known by path.
    arrived: HashSet<PathBuf>,
    /// The answers that were for all.
    for_names: Option<ConflictChoice>,
    for_links: Option<LinkChoice>,
    /// No link can be replaced: a path goes through one that can't be told.
    keeps_links: bool,
    /// How many picks are known by their paths alone.
    untold: usize,
    /// Emptied folders of the item under way, innermost first.
    emptied: Vec<(usize, String)>,
    /// What a server's Move copied inside that item, to remove after it.
    copied: Vec<(usize, String, usize)>,
    /// Links and folders that the spelled paths in use go through. Once one of
    /// them is moved away, what the paths mean is not modelled.
    needed: HashSet<usize>,
    void: bool,
    left: usize,
    refused: usize,
    overwritten: usize,
    kept_both: usize,
    skipped: usize,
}

impl Model {
    fn new(root: &Path, run: Run) -> Self {
        let mut model = Model {
            root: root.to_path_buf(),
            nodes: vec![Node::Folder(BTreeMap::new())],
            run,
            arrived: HashSet::new(),
            for_names: None,
            for_links: None,
            keeps_links: false,
            untold: 0,
            emptied: Vec::new(),
            copied: Vec::new(),
            needed: HashSet::new(),
            void: false,
            left: 0,
            refused: 0,
            overwritten: 0,
            kept_both: 0,
            skipped: 0,
        };
        for (at, item) in all_items(root) {
            let node = model.add(match item {
                Item::File(contents) => Node::File(contents),
                Item::Link(target) => Node::Link(target),
                Item::Folder => Node::Folder(BTreeMap::new()),
            });
            // Sorted, so a folder comes before what is in it.
            let parent = model.find(at.parent().unwrap(), false).unwrap().0;
            model.insert(parent, name_of(&at), node);
        }
        model
    }

    fn add(&mut self, node: Node) -> usize {
        self.nodes.push(node);
        self.nodes.len() - 1
    }

    fn entries(&self, folder: usize) -> &BTreeMap<String, usize> {
        match &self.nodes[folder] {
            Node::Folder(entries) => entries,
            other => panic!("{other:?} is no folder"),
        }
    }

    fn entries_mut(&mut self, folder: usize) -> &mut BTreeMap<String, usize> {
        match &mut self.nodes[folder] {
            Node::Folder(entries) => entries,
            other => panic!("{other:?} is no folder"),
        }
    }

    fn child(&self, folder: usize, name: &str) -> Option<usize> {
        self.entries(folder).get(name).copied()
    }

    fn insert(&mut self, folder: usize, name: &str, node: usize) {
        self.entries_mut(folder).insert(name.to_owned(), node);
    }

    fn take(&mut self, folder: usize, name: &str) {
        let taken = self.entries_mut(folder).remove(name);
        self.void |= taken.is_some_and(|node| self.needed.contains(&node));
    }

    /// The node at `path` and its real path. Links on the way are followed,
    /// and one at the end if `follow`.
    fn find(&self, path: &Path, follow: bool) -> Option<(usize, PathBuf)> {
        self.walk(path, follow, 0)
    }

    fn walk(&self, path: &Path, follow: bool, links: usize) -> Option<(usize, PathBuf)> {
        let parts: Vec<_> = path.strip_prefix(&self.root).ok()?.iter().collect();
        let (mut at, mut real) = (0, self.root.clone());
        for (index, part) in parts.iter().enumerate() {
            let Node::Folder(entries) = &self.nodes[at] else {
                return None;
            };
            at = *entries.get(part.to_str()?)?;
            real.push(part);
            if let Node::Link(target) = &self.nodes[at]
                && (follow || index + 1 < parts.len())
            {
                if links > 30 {
                    return None;
                }
                (at, real) = self.walk(target, true, links + 1)?;
            }
        }
        Some((at, real))
    }

    fn contains(&self, folder: usize, node: usize) -> bool {
        let Node::Folder(entries) = &self.nodes[folder] else {
            return false;
        };
        entries
            .values()
            .any(|inside| *inside == node || self.contains(*inside, node))
    }

    fn free_name(&self, folder: usize, name: &str) -> String {
        (1..)
            .map(|n| match n {
                1 => format!("{name} (copy)"),
                _ => format!("{name} (copy {n})"),
            })
            .find(|free| self.child(folder, free).is_none())
            .unwrap()
    }

    /// What `path` goes through, the targets of links included: nothing of
    /// it may be moved away.
    fn needs(&mut self, path: &Path) {
        let mut at = Some(path);
        while let Some(part) = at.filter(|part| *part != self.root) {
            if let Some((node, _)) = self.find(part, false)
                && self.needed.insert(node)
                && let Node::Link(target) = &self.nodes[node]
            {
                self.needs(&target.clone());
            }
            at = part.parent();
        }
    }

    /// The folder that holds `pick`, its name there and its node, if it is
    /// still where it was: no link is followed. A pick known by its path alone
    /// is what that leads to now.
    fn still_there(&self, pick: &Pick) -> Option<(usize, String, usize)> {
        let name = name_of(&pick.path).to_owned();
        if pick.node.is_none() {
            if pick.path.ancestors().any(|at| self.arrived.contains(at)) {
                return None;
            }
            let (folder, _) = self.find(pick.path.parent()?, true)?;
            let Node::Folder(entries) = &self.nodes[folder] else {
                return None;
            };
            let node = *entries.get(&name)?;
            return Some((folder, name, node));
        }
        let mut folder = 0;
        let below = pick.path.parent()?.strip_prefix(&self.root).unwrap();
        for part in below.iter() {
            let Node::Folder(entries) = &self.nodes[folder] else {
                return None;
            };
            folder = *entries.get(part.to_str()?)?;
        }
        let Node::Folder(entries) = &self.nodes[folder] else {
            return None;
        };
        let node = *entries.get(&name)?;
        (Some(node) == pick.node).then_some((folder, name, node))
    }

    /// Whether `node` is the folder pasted into or holds it.
    fn holds(&self, node: usize, into: usize) -> bool {
        matches!(self.nodes[node], Node::Folder(_)) && (node == into || self.contains(node, into))
    }

    fn ask_name(&mut self, at: &Path) -> ConflictChoice {
        if let Some(choice) = self.for_names {
            return choice;
        }
        let (choice, for_all) = self.run.name_answer(at, &self.root);
        self.for_names = for_all.then_some(choice);
        choice
    }

    fn ask_link(&mut self, at: &Path, merge: bool) -> LinkChoice {
        match self.for_links {
            Some(LinkChoice::Merge) if !merge => {}
            Some(choice) => return choice,
            None => {}
        }
        let (choice, for_all) = self.run.link_answer(at, &self.root, merge);
        if for_all {
            self.for_links = Some(choice);
        }
        choice
    }

    /// A copy of the file or link `item`: a link to a file is copied as that
    /// file.
    fn copy_of(&mut self, item: usize) -> usize {
        let mut node = self.nodes[item].clone();
        if let Node::Link(target) = &node
            && let Some((behind, _)) = self.find(target, true)
            && let Node::File(contents) = &self.nodes[behind]
        {
            node = Node::File(contents.clone());
        }
        self.add(node)
    }

    /// A copy of the folder `item` and everything in it, to be put at `at`.
    fn copy_folder(&mut self, item: usize, at: &Path) -> usize {
        let copy = self.add(Node::Folder(BTreeMap::new()));
        let children: Vec<String> = self.entries(item).keys().cloned().collect();
        for child in children {
            let Some(inside) = self.child(item, &child) else {
                continue;
            };
            let made = match self.nodes[inside] {
                Node::Folder(_) => self.copy_folder(inside, &at.join(&child)),
                _ => self.copy_of(inside),
            };
            self.arrived.insert(at.join(&child));
            self.insert(copy, &child, made);
        }
        copy
    }

    /// Moves or copies `item`, the `name` of `from`, to the free name `free`
    /// of the folder `into`.
    fn place(&mut self, from: usize, name: &str, item: usize, into: usize, at: &Path) {
        let free = name_of(at);
        let placed = match (self.run.kind, &self.nodes[item]) {
            (OpKind::Copy, Node::Folder(_)) => self.copy_folder(item, at),
            (OpKind::Copy, _) => self.copy_of(item),
            _ => {
                self.take(from, name);
                item
            }
        };
        self.arrived.insert(at.to_path_buf());
        self.insert(into, free, placed);
    }

    /// Moves or copies the item `name` of `from` into the folder `into`, which
    /// is at `into_path`. `root` is the picked item being worked on, and
    /// `nested` whether this is something inside it.
    fn transfer(
        &mut self,
        from: usize,
        name: &str,
        into: usize,
        into_path: &Path,
        root: usize,
        nested: bool,
    ) {
        let Some(item) = self.child(from, name) else {
            return;
        };
        let is_copy = self.run.kind == OpKind::Copy;
        let server = self.run.places == Places::OneServer;
        let at = into_path.join(name);
        let is_folder = matches!(self.nodes[item], Node::Folder(_));
        let Some(there) = self.child(into, name) else {
            self.place(from, name, item, into, &at);
            return;
        };
        if is_folder {
            match &self.nodes[there] {
                // A Copy of a picked folder onto itself goes beside it.
                Node::Folder(_) if there == item && is_copy && item == root => {
                    let free = self.free_name(into, name);
                    self.place(from, name, item, into, &into_path.join(free));
                }
                Node::Folder(_) => {
                    // Not into the picked folder itself.
                    if there != item && (there == root || self.contains(root, there)) {
                        self.refused += 1;
                        return;
                    }
                    if there != item || is_copy {
                        self.merge(from, name, item, there, &at, root);
                    }
                }
                Node::Link(target) => {
                    let place = self.find(&target.clone(), true).filter(|(place, _)| {
                        !self.run.blind
                            && matches!(self.nodes[*place], Node::Folder(_))
                            && *place != root
                            && !self.contains(root, *place)
                            && *place != item
                            && !self.contains(*place, item)
                    });
                    match self.ask_link(&at, place.is_some()) {
                        LinkChoice::Merge => {
                            let (place, place_path) = place.unwrap();
                            self.merge(from, name, item, place, &place_path, root);
                        }
                        _ if self.keeps_links => {}
                        _ => {
                            self.overwritten += 1;
                            self.place(from, name, item, into, &at);
                        }
                    }
                }
                Node::File(_) => match self.ask_name(&at) {
                    ConflictChoice::RenameCopy => self.keep_both(from, name, item, into, into_path),
                    ConflictChoice::Skip => self.skipped += 1,
                    // A folder never replaces a file.
                    ConflictChoice::Overwrite => {}
                },
            }
            return;
        }
        let same = self.same_file(from, into, item, there);
        let choice = self.ask_name(&at);
        // A Move doesn't go on where it can't tell whether the two are one: a
        // file, or a link to one, meeting links that only lead to each other.
        if !is_copy
            && choice != ConflictChoice::Skip
            && self.leads_to_a_file(item)
            && self.goes_round(there)
        {
            return;
        }
        match choice {
            ConflictChoice::Skip => self.skipped += 1,
            ConflictChoice::RenameCopy if same => {
                // A copy beside the original, which stays.
                let copy = self.copy_of(item);
                let free = self.free_name(into, name);
                self.arrived.insert(into_path.join(&free));
                self.insert(into, &free, copy);
                self.kept_both += 1;
            }
            ConflictChoice::RenameCopy => self.keep_both(from, name, item, into, into_path),
            ConflictChoice::Overwrite if same => {}
            ConflictChoice::Overwrite => match self.nodes[there] {
                Node::Folder(_) => {}
                Node::Link(_) if self.keeps_links => {}
                _ => {
                    // By one rename on a disk. A server's never replaces, so
                    // there it is copied, and removed after the folder that it
                    // is in.
                    let placed = match is_copy || server {
                        true => self.copy_of(item),
                        false => item,
                    };
                    match (is_copy, server && nested) {
                        (true, _) => {}
                        (false, true) => self.copied.push((from, name.to_owned(), item)),
                        (false, false) => self.take(from, name),
                    }
                    self.arrived.insert(at);
                    self.insert(into, name, placed);
                    self.overwritten += 1;
                }
            },
        }
    }

    fn leads_to_a_file(&self, node: usize) -> bool {
        let behind = match &self.nodes[node] {
            Node::Link(target) => self.find(target, true).map(|(behind, _)| behind),
            _ => Some(node),
        };
        behind.is_some_and(|behind| matches!(self.nodes[behind], Node::File(_)))
    }

    /// Whether following the link `node` never ends.
    fn goes_round(&self, mut node: usize) -> bool {
        for _ in 0..40 {
            let Node::Link(target) = &self.nodes[node] else {
                return false;
            };
            let Some((next, _)) = self.find(target, false) else {
                return false;
            };
            node = next;
        }
        true
    }

    /// Whether the two are one and the same, so that neither a copy onto the
    /// other nor removing one after it is safe. A link that leads to a file
    /// counts as that file.
    fn same_file(&self, from: usize, into: usize, item: usize, there: usize) -> bool {
        let behind = |node: usize| match &self.nodes[node] {
            Node::Link(target) => self.find(target, true).map(|(behind, _)| behind),
            _ => Some(node),
        };
        match behind(item) {
            Some(file) if matches!(self.nodes[file], Node::File(_)) => behind(there) == Some(file),
            // A link to a folder, or to nothing: only the very same entry.
            _ => item == there && from == into,
        }
    }

    fn keep_both(&mut self, from: usize, name: &str, item: usize, into: usize, into_path: &Path) {
        let free = self.free_name(into, name);
        self.kept_both += 1;
        self.place(from, name, item, into, &into_path.join(free));
    }

    /// Moves or copies what is in the folder `item` into `into`.
    fn merge(
        &mut self,
        from: usize,
        name: &str,
        item: usize,
        into: usize,
        into_path: &Path,
        root: usize,
    ) {
        let children: Vec<String> = self.entries(item).keys().cloned().collect();
        for child in children {
            self.transfer(item, &child, into, into_path, root, true);
        }
        if self.run.kind == OpKind::Move {
            self.emptied.push((from, name.to_owned()));
        }
    }

    /// The operation on `picks` into the folder spelled `dest`.
    fn run(&mut self, picks: &[PathBuf], dest: &Path) {
        let (into, into_path) = self.find(dest, true).unwrap();
        self.needs(dest);
        self.needs(&into_path.clone());
        let is_move = self.run.kind == OpKind::Move;
        let picks: Vec<Pick> = picks
            .iter()
            .filter(|path| !is_move || path.parent() != Some(dest))
            .map(|path| {
                let folder = self.find(path.parent().unwrap(), true).unwrap().1;
                let real = folder.join(name_of(path));
                if self.run.blind && folder != path.parent().unwrap() {
                    self.keeps_links |= is_move;
                    self.untold += 1;
                    return Pick {
                        path: path.clone(),
                        node: None,
                    };
                }
                let node = self.find(&real, false).expect("it was picked").0;
                Pick {
                    path: real,
                    node: Some(node),
                }
            })
            .collect();
        // First all that one rename can move.
        let mut waiting = Vec::new();
        for pick in picks {
            if !is_move {
                waiting.push(pick);
                continue;
            }
            match self.still_there(&pick) {
                Some((from, name, node))
                    if self.child(into, &name).is_none() && !self.holds(node, into) =>
                {
                    self.take(from, &name);
                    self.insert(into, &name, node);
                }
                // A rename that fails is tried again at the item's turn.
                _ => waiting.push(pick),
            }
        }
        // Then what can't go at all is refused.
        waiting.retain(|pick| {
            let there = self.still_there(pick);
            let goes = !there.is_some_and(|(_, _, node)| self.holds(node, into));
            self.refused += usize::from(!goes);
            goes
        });
        // Then the rest, one after another, with questions.
        let mut waiting = VecDeque::from(waiting);
        while let Some(pick) = waiting.pop_front() {
            // A Move keeps every link from the start; a Copy while a path that
            // can't be told is under way or still to come.
            if !is_move {
                self.keeps_links = pick.node.is_none() || waiting.iter().any(|p| p.node.is_none());
            }
            let Some((from, name, node)) = self.still_there(&pick) else {
                self.left += 1;
                continue;
            };
            let needed = self.needed.clone();
            if pick.node.is_none() {
                self.needs(pick.path.parent().unwrap());
            }
            self.transfer(from, &name, into, &into_path, node, false);
            for (holder, name, node) in std::mem::take(&mut self.copied) {
                if self.child(holder, &name) == Some(node) {
                    self.take(holder, &name);
                }
            }
            for (holder, name) in std::mem::take(&mut self.emptied) {
                let empty = self.child(holder, &name).is_some_and(|folder| {
                    matches!(&self.nodes[folder], Node::Folder(entries) if entries.is_empty())
                });
                if empty {
                    self.take(holder, &name);
                }
            }
            self.needed = needed;
        }
    }

    /// The tree as [`all_items`] tells it.
    fn items(&self) -> BTreeMap<PathBuf, Item> {
        let mut items = BTreeMap::new();
        self.collect(0, &self.root, &mut items);
        items
    }

    fn collect(&self, folder: usize, at: &Path, items: &mut BTreeMap<PathBuf, Item>) {
        for (name, node) in self.entries(folder) {
            let path = at.join(name);
            let item = match &self.nodes[*node] {
                Node::File(contents) => Item::File(contents.clone()),
                Node::Link(target) => Item::Link(target.clone()),
                Node::Folder(_) => {
                    self.collect(*node, &path, items);
                    Item::Folder
                }
            };
            items.insert(path, item);
        }
    }
}

fn name_of(path: &Path) -> &str {
    path.file_name().unwrap().to_str().unwrap()
}

/// Three folders with a random tree each: files that all differ, and links to
/// folders and to files.
fn tree(dice: &mut Dice) -> PathBuf {
    let root = std::fs::canonicalize(tempdir()).unwrap();
    let mut folders: Vec<PathBuf> = PICKED_FROM.iter().map(|name| root.join(name)).collect();
    folders.iter().for_each(folder);
    for _ in 0..2 {
        for at in folders.clone() {
            for name in NAMES {
                let path = at.join(name);
                if !present(&path) && dice.roll(4) == 0 {
                    folder(&path);
                    folders.push(path);
                }
            }
        }
    }
    let mut files = Vec::new();
    for at in &folders {
        for name in NAMES {
            let path = at.join(name);
            if present(&path) {
                continue;
            }
            match dice.roll(7) {
                0 | 1 => {
                    put(&path, format!("file {}", files.len()).as_bytes());
                    files.push(path);
                }
                2 | 3 => link(dice.pick(&folders), &path),
                4 if !files.is_empty() => link(dice.pick(&files), &path),
                _ => {}
            }
        }
    }
    root
}

/// A random spelling of a folder, often through links.
fn some_folder(dice: &mut Dice, root: &Path) -> PathBuf {
    let mut at = root.join(dice.pick(&PICKED_FROM));
    for _ in 0..dice.roll(4) {
        let next = at.join(dice.pick(&NAMES));
        if next.is_dir() {
            at = next;
        }
    }
    at
}

/// The destination, as spelled: a real folder, or one reached through links.
fn some_destination(dice: &mut Dice, root: &Path) -> PathBuf {
    match dice.roll(5) {
        0 => std::fs::canonicalize(some_folder(dice, root)).unwrap(),
        1 => some_folder(dice, root),
        2 => root.join("way"),
        _ => root.join("d"),
    }
}

/// The paths to pick: any items, and more often than chance would have it,
/// ones that meet: something in the destination and the same again by another
/// spelling, or a folder around the destination by way of a picked link.
fn some_picks(dice: &mut Dice, root: &Path, dest: &Path) -> Vec<PathBuf> {
    let real_dest = std::fs::canonicalize(dest).unwrap();
    let mut picks: Vec<PathBuf> = Vec::new();
    let add = |picks: &mut Vec<PathBuf>, pick: PathBuf| {
        if present(&pick) && picks.len() < 6 && !picks.contains(&pick) {
            picks.push(pick);
        }
    };
    let around: Vec<_> = real_dest
        .ancestors()
        .take_while(|folder| {
            PICKED_FROM
                .iter()
                .any(|name| folder.starts_with(root.join(name)))
        })
        .collect();
    if !around.is_empty() && dice.roll(5) == 0 {
        let holder = dice.pick(&around);
        let to = root.join("around");
        link(holder.parent().unwrap(), &to);
        add(&mut picks, to.join(name_of(holder)));
        add(&mut picks, to);
    }
    for n in 0..8 {
        let inside = match dice.roll(3) {
            0 => real_dest.join(dice.pick(&NAMES)),
            _ => some_folder(dice, root),
        };
        let pick = inside.join(dice.pick(&NAMES));
        add(&mut picks, pick.clone());
        if present(&pick) && pick.starts_with(&real_dest) && dice.roll(2) == 0 {
            let to = root.join(format!("again{n}"));
            link(pick.parent().unwrap(), &to);
            add(&mut picks, to.join(name_of(&pick)));
        }
    }
    // In any order.
    for last in (1..picks.len()).rev() {
        picks.swap(last, dice.roll(last + 1));
    }
    picks
}

/// Names the seed of a run that panics, also from inside the engine.
struct Seed(Run);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("failed: {:?}", self.0);
        }
    }
}

/// Over a disk and over a simulated server, which has nothing but paths.
#[tokio::test]
async fn random_operations_from_several_folders_match_a_model_of_the_disk() {
    let (mut left, mut overwritten, mut kept_both, mut skipped) = (0, 0, 0, 0);
    let (mut refused, mut copies, mut blind, mut linked) = (0, 0, 0, 0);
    for seed in 0..1200 {
        let mut dice = Dice(seed);
        let run = Run::new(seed, &mut dice);
        let _named = Seed(run);
        let root = tree(&mut dice);
        link(root.join("d"), root.join("way"));
        let dest = match run.blind {
            // Such a server is pasted into by real paths here: what arrives by
            // another one isn't seen, which is its documented limit.
            true => std::fs::canonicalize(some_destination(&mut dice, &root)).unwrap(),
            false => some_destination(&mut dice, &root),
        };
        let picks = some_picks(&mut dice, &root, &dest);

        let before = all_items(&root);
        let mut model = Model::new(&root, run);
        assert_eq!(model.items(), before, "{run:?}");
        model.run(&picks, &dest);
        if model.void {
            cleanup(root);
            continue;
        }

        let backend = Steps {
            // By name, as the model goes through a folder.
            listed_at: Some(("", 0)),
            blind: run.blind,
            ..run.places.backend()
        };
        let errors = RefCell::new(Vec::new());
        let went = paste_with(
            run.places,
            backend,
            run.kind,
            &picks,
            &dest,
            |asked| {
                let at = real_entry(&asked.dest.path).unwrap();
                run.link_answer(&at, &root, asked.merge == MergeOffer::Possible)
            },
            |asked| run.name_answer(&real_entry(&asked.dest.path).unwrap(), &root),
        )
        .await;
        errors.borrow_mut().extend(went.errors);
        let after = all_items(&root);
        let expected = model.items();
        if after != expected {
            let short = |path: &Path| path.strip_prefix(&root).unwrap_or(path).to_path_buf();
            let listed = |items: &BTreeMap<PathBuf, Item>, other: &BTreeMap<PathBuf, Item>| {
                items
                    .iter()
                    .filter(|(at, item)| other.get(*at) != Some(item))
                    .map(|(at, item)| format!("{:?} {item:?}", short(at)))
                    .collect::<Vec<_>>()
            };
            panic!(
                "{run:?}: {:?} into {:?}\nerrors {errors:?}\n\
                 on the disk only {:#?}\nin the model only {:#?}\nbefore {:#?}",
                picks.iter().map(|at| short(at)).collect::<Vec<_>>(),
                short(&dest),
                listed(&after, &expected),
                listed(&expected, &after),
                listed(&before, &BTreeMap::new()),
            );
        }
        left += model.left;
        overwritten += model.overwritten;
        kept_both += model.kept_both;
        skipped += model.skipped;
        refused += model.refused;
        copies += usize::from(run.kind == OpKind::Copy);
        blind += usize::from(model.untold > 0);
        linked += usize::from(std::fs::canonicalize(&dest).is_ok_and(|real| real != dest));
        cleanup(root);
    }
    let reached = [
        left,
        overwritten,
        kept_both,
        skipped,
        refused,
        copies,
        blind,
        linked,
    ];
    assert!(reached.iter().all(|times| *times > 100), "{reached:?}");
}
