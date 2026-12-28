//! Random Moves of items from several folders, compared with a model of the
//! disk.
//!
//! The model holds the tree as nodes. A picked item is the node that its path
//! led to at the start, and the folders that really held it then. At its turn
//! it is moved only if it is still there, in real folders and under its name.

use std::cell::RefCell;
use std::collections::BTreeMap;

use super::*;

const PICKED_FROM: [&str; 3] = ["d", "p", "q"];
const NAMES: [&str; 3] = ["x", "y", "z"];

#[derive(Clone, Debug)]
enum Node {
    Folder(BTreeMap<String, usize>),
    File(String),
    Link(PathBuf),
}

/// How a question about a name is answered. It depends on the seed and the
/// place alone, so that the model and the engine are told the same whatever
/// order they ask in.
fn answer(seed: u64, at: &Path, root: &Path, sides: usize) -> usize {
    let below = at.strip_prefix(root).unwrap().to_string_lossy();
    let start = below.bytes().fold(seed, |sum, byte| {
        sum.wrapping_mul(31).wrapping_add(u64::from(byte))
    });
    Dice(start).roll(sides)
}

fn name_answer(seed: u64, at: &Path, root: &Path) -> ConflictChoice {
    match answer(seed, at, root, 4) {
        0 => ConflictChoice::Skip,
        1 => ConflictChoice::RenameCopy,
        _ => ConflictChoice::Overwrite,
    }
}

fn link_answer(seed: u64, at: &Path, root: &Path, merge: bool) -> LinkChoice {
    if merge && answer(seed, at, root, 2) == 0 {
        LinkChoice::Merge
    } else {
        LinkChoice::Overwrite
    }
}

/// One picked item as the model sees it.
struct Pick {
    /// Where it really was at the start.
    real: PathBuf,
    node: usize,
}

struct Model {
    root: PathBuf,
    nodes: Vec<Node>,
    seed: u64,
    /// On a server a file takes another's place as a copy: a link to a file
    /// becomes that file.
    server: bool,
    /// What waits for its turn.
    waiting: Vec<Pick>,
    /// Emptied folders of the item under way, innermost first.
    emptied: Vec<(usize, String)>,
    left: usize,
    overwritten: usize,
    kept_both: usize,
    skipped: usize,
}

impl Model {
    fn new(root: &Path, seed: u64, server: bool) -> Self {
        let mut model = Model {
            root: root.to_path_buf(),
            nodes: vec![Node::Folder(BTreeMap::new())],
            seed,
            server,
            waiting: Vec::new(),
            emptied: Vec::new(),
            left: 0,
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
        self.entries_mut(folder).remove(name);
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

    /// The folder that holds `pick`, its name there and its node, if it is
    /// still where it was: no link is followed.
    fn still_there(&self, pick: &Pick) -> Option<(usize, String, usize)> {
        let mut folder = 0;
        let below = pick.real.parent()?.strip_prefix(&self.root).unwrap();
        for part in below.iter() {
            let Node::Folder(entries) = &self.nodes[folder] else {
                return None;
            };
            folder = *entries.get(part.to_str()?)?;
        }
        let Node::Folder(entries) = &self.nodes[folder] else {
            return None;
        };
        let name = name_of(&pick.real).to_owned();
        let node = *entries.get(&name)?;
        (node == pick.node).then_some((folder, name, node))
    }

    /// What the node `file` is once it has been moved over something.
    fn as_placed(&mut self, file: usize) -> usize {
        if self.server
            && let Node::Link(target) = &self.nodes[file]
            && let Some((behind, _)) = self.find(target, true)
            && let Node::File(contents) = &self.nodes[behind]
        {
            let contents = contents.clone();
            return self.add(Node::File(contents));
        }
        file
    }

    /// Moves the item `name` of `from` into the folder `into`, which is at
    /// `into_path`. `root` is the picked item being worked on.
    fn transfer(&mut self, from: usize, name: &str, into: usize, into_path: &Path, root: usize) {
        let Some(item) = self.child(from, name) else {
            return;
        };
        let at = into_path.join(name);
        let is_folder = matches!(self.nodes[item], Node::Folder(_));
        let Some(there) = self.child(into, name) else {
            self.take(from, name);
            self.insert(into, name, item);
            return;
        };
        if is_folder {
            match &self.nodes[there] {
                Node::Folder(_) => {
                    // Not into the picked folder itself.
                    if there != item && (there == root || self.contains(root, there)) {
                        return;
                    }
                    if there != item {
                        self.merge(from, name, item, there, &at, root);
                    }
                }
                Node::Link(target) => {
                    let place = self.find(&target.clone(), true).filter(|(place, _)| {
                        matches!(self.nodes[*place], Node::Folder(_))
                            && *place != root
                            && !self.contains(root, *place)
                            && *place != item
                            && !self.contains(*place, item)
                    });
                    match link_answer(self.seed, &at, &self.root, place.is_some()) {
                        LinkChoice::Merge => {
                            let (place, place_path) = place.unwrap();
                            self.merge(from, name, item, place, &place_path, root);
                        }
                        _ => {
                            self.overwritten += 1;
                            self.take(from, name);
                            self.insert(into, name, item);
                        }
                    }
                }
                Node::File(_) => match name_answer(self.seed, &at, &self.root) {
                    ConflictChoice::RenameCopy => self.keep_both(from, name, item, into),
                    ConflictChoice::Skip => self.skipped += 1,
                    // A folder never replaces a file.
                    ConflictChoice::Overwrite => {}
                },
            }
            return;
        }
        let same = self.same_file(from, into, item, there);
        match name_answer(self.seed, &at, &self.root) {
            ConflictChoice::Skip => self.skipped += 1,
            ConflictChoice::RenameCopy if same => {
                // A copy beside the original, which stays. A link to a file
                // is copied as that file.
                let copy = self.copy_of(item);
                let free = self.free_name(into, name);
                self.insert(into, &free, copy);
                self.kept_both += 1;
            }
            ConflictChoice::RenameCopy => self.keep_both(from, name, item, into),
            ConflictChoice::Overwrite if same => {}
            ConflictChoice::Overwrite => {
                if !matches!(self.nodes[there], Node::Folder(_)) {
                    let placed = self.as_placed(item);
                    self.take(from, name);
                    self.insert(into, name, placed);
                    self.overwritten += 1;
                }
            }
        }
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

    /// What a copy of the file or link `item` holds.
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

    fn keep_both(&mut self, from: usize, name: &str, item: usize, into: usize) {
        let free = self.free_name(into, name);
        self.take(from, name);
        self.insert(into, &free, item);
        self.kept_both += 1;
    }

    /// Moves what is in the folder `item` into `into`.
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
            self.transfer(item, &child, into, into_path, root);
        }
        self.emptied.push((from, name.to_owned()));
    }

    /// The Move of `picks` into the real folder `dest`.
    fn run(&mut self, picks: &[PathBuf], dest: &Path) {
        let (into, _) = self.find(dest, true).unwrap();
        let picks: Vec<Pick> = picks
            .iter()
            .filter(|path| path.parent() != Some(dest))
            .map(|path| {
                let folder = self.find(path.parent().unwrap(), true).unwrap().1;
                let real = folder.join(name_of(path));
                let node = self.find(&real, false).expect("it was picked").0;
                Pick { real, node }
            })
            .collect();
        // First all that one rename can move.
        for pick in picks {
            match self.still_there(&pick) {
                Some((from, name, node)) => {
                    if self.child(into, &name).is_some() {
                        self.waiting.push(pick);
                    } else {
                        self.take(from, &name);
                        self.insert(into, &name, node);
                    }
                }
                None => self.left += 1,
            }
        }
        // Then the rest, one after another, with questions.
        for pick in std::mem::take(&mut self.waiting) {
            let Some((from, name, node)) = self.still_there(&pick) else {
                self.left += 1;
                continue;
            };
            self.transfer(from, &name, into, dest, node);
            for (holder, name) in std::mem::take(&mut self.emptied) {
                let empty = self
                    .child(holder, &name)
                    .is_some_and(|folder| self.entries(folder).is_empty());
                if empty {
                    self.take(holder, &name);
                }
            }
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

/// Over a disk and over a simulated server, which has nothing but paths.
#[tokio::test]
async fn random_moves_from_several_folders_match_a_model_of_the_disk() {
    let (mut left, mut overwritten, mut kept_both, mut skipped) = (0, 0, 0, 0);
    for seed in 0..800 {
        let places = [Places::OneDisk, Places::OneServer][(seed % 2) as usize];
        let mut dice = Dice(seed);
        let root = tree(&mut dice);
        // A real folder. Most often the first, which is picked from too.
        let dest = match dice.roll(3) {
            0 => std::fs::canonicalize(some_folder(&mut dice, &root)).unwrap(),
            _ => root.join("d"),
        };
        let mut picks: Vec<PathBuf> = Vec::new();
        for _ in 0..20 {
            let pick = some_folder(&mut dice, &root).join(dice.pick(&NAMES));
            // Not the destination or a folder around it.
            let real = real_entry(&pick).filter(|_| present(&pick));
            if real.is_some_and(|real| !dest.starts_with(real))
                && picks.len() < 5
                && !picks.contains(&pick)
            {
                picks.push(pick);
            }
        }

        let before = all_items(&root);
        let mut model = Model::new(&root, seed, places == Places::OneServer);
        assert_eq!(model.items(), before, "seed {seed}");
        model.run(&picks, &dest);

        let backend = Steps {
            // By name, as the model goes through a folder.
            listed_at: Some(("", 0)),
            ..places.backend()
        };
        let errors = RefCell::new(Vec::new());
        let went = paste_with(
            places,
            backend,
            OpKind::Move,
            &picks,
            &dest,
            |asked| {
                let merge = asked.merge == MergeOffer::Possible;
                (link_answer(seed, &asked.dest.path, &root, merge), false)
            },
            |asked| (name_answer(seed, &asked.dest.path, &root), false),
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
                "seed {seed}, {places:?} {:?} into {:?}\nerrors {errors:?}\n\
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
        cleanup(root);
    }
    let reached = [left, overwritten, kept_both, skipped];
    assert!(reached.iter().all(|times| *times > 100), "{reached:?}");
}
