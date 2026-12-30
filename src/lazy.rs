//! Lazy conditional branches inside `for` rows (prototype).
//!
//! A branch of a `for`'s row chosen to be made only where its record shows it (`Compiler::row_branch`,
//! `docs/design-deferred-include.md` §13) is, when it can be, compiled ONCE into a relocatable `LazyProto`
//! instead of being unrolled per row. Each row keeps only a tiny `LazySlot` (two bound size
//! properties `slot_w`/`slot_h`, two no-op edge instructions marking the splice point, and its
//! finalized enclosing transforms/visibility/scroll container).
//!
//! At run time, when a slot's condition becomes true, an instance is stamped from its
//! prototype into tail storage (or a freed block from the per-prototype free list — every
//! instance of a prototype has identical sizes, so no compaction is needed) and spliced into
//! the instruction, behavior, rule, and zone walking orders without re-reading or
//! re-preparing the whole scene. When the condition stops holding for the grace time, the
//! instance is detached and its storage block returned to the prototype's free list.

use crate::names::NameMap;
use crate::scene::*;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[path = "lazy_cut.rs"]
pub mod cut;

/// Placeholder `PropId`s written by a prototype's final two `Behavior::Bind`s; relocated to
/// `slot.size_w` and `slot.size_h` when an instance is stamped.
pub const SIZE_W_PLACEHOLDER: PropId = PropId(u32::MAX - 1);
pub const HOST_ID: u32 = 1 << 31;
pub const SIZE_H_PLACEHOLDER: PropId = PropId(u32::MAX - 2);

/// Whether a row's branch chosen to be made only where shown (`Compiler::row_branch`) is stamped from a
/// prototype when it can be (the default): `PLEAMAR_BRANCHES=reread` reads the scene again for each,
/// `PLEAMAR_BRANCHES=off` makes them all in every row.
pub fn enabled() -> bool {
    crate::language::rows::stamp_branches()
}

/// Grace time (seconds) before a hidden instance is detached and its block given to the next one:
/// the same as a branch read again is let go after, `PLEAMAR_LET_GO_BRANCH_SECS` (30 s).
pub fn keep_secs() -> f32 {
    crate::language::rows::branch_keep()
}

/// Rows as instances (`PLEAMAR_LAZY_ROWS=0` turns them off): a `for`'s row directly in a
/// list that scrolls is compiled once as a prototype and attached only while it is near what the list
/// shows (`docs/design-deferred-include.md` §14). Off: nothing changes.
pub fn rows_enabled() -> bool {
    #[cfg(test)]
    if ROWS_OFF.with(std::cell::Cell::get) {
        return false;
    }
    !std::env::var("PLEAMAR_LAZY_ROWS").is_ok_and(|v| matches!(v.trim(), "0" | "off" | "no")) && enabled()
}

#[cfg(test)]
thread_local! {
    /// Said by a test of the lists that still make their rows and read again for more.
    pub static ROWS_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A branch that cannot itself be stamped is made with its row. Above this
/// weight (`PLEAMAR_LAZY_ROWS_INNER`) keep the old way of making rows.
pub fn row_inner_max() -> usize {
    std::env::var("PLEAMAR_LAZY_ROWS_INNER").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4000)
}

/// How long a row instance far from the view is kept before it is detached (`PLEAMAR_LAZY_ROWS_SECS`,
/// 60 s): whoever goes up a list comes back down, and making its rows again is what a scroll costs most.
pub fn row_keep_secs() -> f32 {
    static SECS: std::sync::LazyLock<f32> = std::sync::LazyLock::new(|| std::env::var("PLEAMAR_LAZY_ROWS_SECS").ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(60.0));
    *SECS
}

/// And one that moves by itself, with the scene's `time` or an image of several frames: kept, it has the
/// whole window going round for what nobody sees.
pub const MOVING_ROW_KEEP: f32 = 5.0;

/// What all those rows may weigh together (`PLEAMAR_LAZY_ROWS_KEPT`): past it the ones away the longest
/// go before their time. In instructions, properties and behaviors; some 120 rows of a chat.
pub fn rows_kept() -> usize {
    static MOST: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| std::env::var("PLEAMAR_LAZY_ROWS_KEPT").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(240_000));
    *MOST
}

/// All lazy branch prototypes and per-row slots attached to a compiled `Scene`.
/// Empty when no branch is stamped (`PLEAMAR_BRANCHES=reread` or `off`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct LazyBranches {
    /// Each prototype once, whoever else holds it (the unit it came from, kept by the unit cache; a
    /// scene kept to be given back): nothing writes one after it is made.
    #[serde(with = "crate::scene_disk::shared_each")]
    pub protos: Vec<Arc<LazyProto>>,
    pub slots: Vec<LazySlot>,
    /// Sites written inside each row prototype. Their splice points are relative to the row.
    pub nested: HashMap<u32, Vec<LazySlot>>,
    pub base_slots: usize,
    pub row_notes: std::collections::BTreeSet<String>,
    pub public_events: HashMap<u32, SignalId>,
    pub base_instrs: usize,
    pub base_behaviors: usize,
    pub base_rules: usize,
    pub base_zones: usize,
    pub base_zblocks: usize,
    pub base_props: usize,
    pub base_facts: usize,
    #[serde(default)]
    pub base_zone_springs: usize,
    pub next_zparent: u32,
    /// Units mounted in this scene (`crate::units::add_instance`): each distinct `UnitKey` and the
    /// index of its proto in `protos`, so the same unit mounted at many places is one proto.
    #[serde(default)]
    pub units: Vec<(crate::units::UnitKey, u32)>,
    /// What each unit added to the scene once (`crate::units::add_instance`), by its key: where its
    /// own texts and images start in the scene's.
    #[serde(default)]
    pub unit_own: Vec<(crate::units::UnitKey, u32, u32)>,
    /// The images each mount of a unit's proto has of its own (`units::mount::own_images_for`), and
    /// those made so.
    #[serde(default)]
    pub mount_images: HashMap<u32, Vec<crate::units::mount::MountImage>>,
    #[serde(default)]
    pub mount_made: std::collections::HashSet<u32>,
    /// The scene's names, the first of each, for the units' instances to find globals by name in
    /// (`crate::units::add_instance`): made once and grown with the scene, not kept on disk.
    #[serde(skip)]
    pub names: NameIndex,
    /// Added by track H: where each unit mounted comes from (`crate::units::reload`), and the files
    /// the host itself read (a change in one of them is the host's: the whole scene is read again).
    #[serde(default)]
    pub unit_sources: Vec<crate::units::UnitSource>,
    #[serde(default)]
    pub host_files: Vec<std::path::PathBuf>,
    #[serde(default)]
    pub deferred_units: Vec<crate::units::DeferredUnit>,
    #[serde(default)]
    pub deferred_bindings: Vec<crate::units::mount::Bindings>,
    #[serde(default)]
    pub deferred_shared: crate::units::mount::Bindings,
    #[serde(default)]
    pub choice_sets: Vec<Vec<SlotChoice>>,
    #[serde(skip)]
    pub deferred_touched: bool,
    /// Its prototypes were cut (`cut::cut_scene`), and where each one cut from another is in
    /// `protos`, by its address.
    #[serde(skip)]
    pub cut: bool,
    #[serde(skip)]
    pub part_ids: HashMap<usize, u32>,
}

/// The first fact, text, property and signal of a scene with each name (`LazyBranches::names`).
/// It remembers how far it has read each list: a list grown since is read from there on, one
/// shorter (let go back to as read) is read again.
#[derive(Clone, Debug, Default)]
pub struct NameIndex {
    pub facts: NameMap<&'static str, u32>,
    pub texts: NameMap<&'static str, u32>,
    pub props: NameMap<&'static str, u32>,
    pub signals: NameMap<&'static str, u32>,
    read: [usize; 4],
}

impl NameIndex {
    /// Brought up to `scene`'s lists (cheap when nothing changed).
    pub fn update(&mut self, facts: &[(&'static str, f32)], texts: &[(&'static str, String)], props: &[(&'static str, f32, Spring)], signals: &[(&'static str, bool)]) {
        fn grow<'a>(map: &mut NameMap<&'static str, u32>, read: &mut usize, names: impl ExactSizeIterator<Item = &'static str>) {
            let len = names.len();
            if len < *read {
                map.clear();
                *read = 0;
            }
            for (k, n) in names.enumerate().skip(*read) {
                map.entry(n).or_insert(k as u32);
            }
            *read = len;
        }
        grow(&mut self.facts, &mut self.read[0], facts.iter().map(|f| f.0));
        grow(&mut self.texts, &mut self.read[1], texts.iter().map(|t| t.0));
        grow(&mut self.props, &mut self.read[2], props.iter().map(|p| p.0));
        grow(&mut self.signals, &mut self.read[3], signals.iter().map(|s| s.0));
    }
}

impl LazyBranches {
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn choices<'a>(&'a self, slot: &'a LazySlot) -> &'a [SlotChoice] {
        slot.choice_set.map_or(&slot.choices, |set| &self.choice_sets[set as usize])
    }

    /// The proto of the unit `key` in this scene, if it was added already.
    pub fn unit_proto(&self, key: crate::units::UnitKey) -> Option<u32> {
        self.units.iter().find(|(k, _)| *k == key).map(|&(_, p)| p)
    }
}

/// The scene as it was read: every instance attached at run time (all at the tail of its lists)
/// taken away. The render lets go of a scene so (`from_file::let_go`), to be given back as read.
pub fn back_to_base(scene: &mut Scene) {
    if scene.lazy.is_empty() {
        return;
    }
    let l = &scene.lazy;
    let (i, p, b, z, r, zb, zs, f) = (l.base_instrs, l.base_props, l.base_behaviors, l.base_zones, l.base_rules, l.base_zblocks, l.base_zone_springs, l.base_facts);
    if l.base_slots > 0 { scene.lazy.slots.truncate(l.base_slots); }
    scene.instrs.truncate(i);
    scene.props.truncate(p);
    scene.behaviors.truncate(b);
    scene.zones.truncate(z);
    scene.rules.truncate(r);
    scene.zblocks.truncate(zb);
    scene.zone_springs.truncate(zs);
    scene.facts.truncate(f);
}

/// A conditional branch compiled once for one template row (`row_k`), ready to be stamped
/// into any row's slot at run time.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct LazyProto {
    pub row_var: String,
    pub row_model: String,
    pub row_k: usize,
    pub row_keyed: bool,
    pub row_count: Option<FactId>,
    pub src_props: usize,
    pub src_instrs: usize,
    pub src_behaviors: usize,
    pub src_zblocks: usize,
    pub src_facts: usize,
    pub src_zparent: u32,
    pub src_copies: usize,
    pub copies_span: usize,
    pub zparent_span: u32,
    pub instrs: Vec<Instr>,
    pub props: Vec<(&'static str, f32, Spring)>,
    pub behaviors: Vec<Behavior>,
    /// Local zones: `at` is `0..instrs.len()`, `under` holds only transforms inside the
    /// prototype (enclosing transforms come from `LazySlot::under`), `within` is either a
    /// local `ZoneId` (`0..zones.len()`) or `None` (inherits `LazySlot::within`), `zblock`
    /// is local `0..zblocks.len()` or `None` (inherits `LazySlot::zblock`).
    pub zones: Vec<Zone>,
    /// Local rules: every `ZoneId` is local `0..zones.len()`.
    pub rules: Vec<Rule>,
    /// Local `z:` blocks: `range` is `0..instrs.len()`.
    pub zblocks: Vec<ZBlock>,
    /// Local zone hover/press springs: `ZoneId` is local `0..zones.len()`.
    pub zone_springs: Vec<(ZoneId, PropId, PropId)>,
    /// Local facts created inside the prototype (e.g. a scrolling stack's `.grab`/`.pinned`).
    pub facts: Vec<(&'static str, f32)>,
    pub prop_aliases: Vec<(&'static str, PropId)>,
    /// Counter-generated names created inside the prototype (for `carry_name`).
    pub counters: Vec<(String, usize)>,
    /// Properties of its row declared before it whose spring it sets (a named list's `.scroll`):
    /// given to the row's own when an instance is attached.
    #[serde(default)]
    pub springs: Vec<(PropId, Spring)>,
    /// Row-dependent external (base) IDs referenced by this prototype, as `(id_in_row_k, name)`.
    pub ext_facts: Vec<(FactId, String)>,
    pub ext_texts: Vec<(TextId, String)>,
    pub ext_props: Vec<(PropId, String)>,
    pub ext_images: Vec<(ImageId, String)>,
    /// What it hides, cut from it (`cut`): then this is what is left, `whole` is as it was compiled
    /// (`None`: nothing was cut) and `own` says which of the whole's lists are here. Worked out when
    /// the scene is read, never kept on the disk.
    #[serde(skip)]
    pub whole: Option<Arc<LazyProto>>,
    #[serde(skip)]
    pub parts: Vec<cut::Part>,
    #[serde(skip)]
    pub own: Option<Box<cut::Own>>,
    /// `counters` by the name each makes: one for the prototype and its parts.
    #[serde(skip)]
    pub counter_names: std::sync::OnceLock<Arc<HashMap<String, (String, usize)>>>,
}

impl LazyProto {
    pub fn counter_names(&self) -> &Arc<HashMap<String, (String, usize)>> {
        self.counter_names.get_or_init(|| Arc::new(self.counters.iter().map(|(p, n)| (format!("{p}{n}"), (p.clone(), *n))).collect()))
    }
}

/// Per-row lightweight slot in the base scene for one lazy branch.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct LazySlot {
    pub proto: u32,
    pub row_k: usize,
    /// Condition (row presence && branch `show:`), reading only base facts.
    pub when: Expr,
    /// Base instruction index to splice BEFORE (the slot's closing no-op `Transform(None)`).
    pub at_instr: usize,
    /// Base behavior index to splice BEFORE.
    pub at_behavior: usize,
    /// Base rule index to splice BEFORE.
    pub at_rule: usize,
    /// Base properties bound to the branch's measured width and height.
    pub size_w: PropId,
    pub size_h: PropId,
    /// Finalized enclosing transforms from the outer stacks/groups (harvested from the sentinel candidate).
    pub under: Vec<Transform>,
    /// Finalized enclosing visibility expression from the outer stacks/groups.
    pub visible: Option<Expr>,
    /// Finalized enclosing scrolling container zone, for wheel/drag nesting and `in_sight` clipping.
    pub within: Option<ZoneId>,
    /// Finalized enclosing `z:` block, if any.
    pub zblock: Option<u32>,
    /// Pre-resolved row-dependent external ID maps: `(proto_row_id, this_row_id)`, sorted by first element.
    pub row_facts: Vec<(u32, u32)>,
    pub row_texts: Vec<(u32, u32)>,
    pub row_props: Vec<(u32, u32)>,
    pub row_images: Vec<(u32, u32)>,
    /// A whole row as an instance (§14): detached, its size stays what it measured; `present` is its
    /// row's presence alone (`when` is that times «near what its list shows»).
    #[serde(default)]
    pub row: bool,
    #[serde(default)]
    pub present: Option<Expr>,
    /// A row as an instance: the list's scroll it is placed against and where it starts (its `at`
    /// in the layout), so the rows nearest to what the list shows are measured first.
    #[serde(default)]
    pub row_scroll: Option<PropId>,
    #[serde(default)]
    pub row_at: Option<Expr>,
    /// A row as an instance: whether its span is inside what the list shows, and how much the list
    /// shows along: the rows in sight are made exact before the paint, the rest over later frames.
    #[serde(default)]
    pub row_in_view: Option<Expr>,
    #[serde(default)]
    pub row_seen: Option<Expr>,
    /// What the slot is: `None`, a row's branch (made from its row's template: names carried from
    /// the prototype's row to `row_k`, its row presence read for `row_k`); `Some`, an instance of a
    /// unit mounted at a site (`crate::units::add_instance`), which may itself be inside a row. An
    /// instance's names are not carried to a row, and `row_*` map the unit's `ext_*` ids (by name)
    /// to this instance's host ids.
    #[serde(default)]
    pub instance: Option<Box<InstanceOf>>,
    /// A unit's instance: its proto's signals (`UnitProto::ext_signals`, by name) and this
    /// instance's host signals, `(proto_id, host_id)` sorted. Empty for a row's branch, whose
    /// signals are the scene's own.
    #[serde(default)]
    pub row_signals: Vec<(u32, u32)>,
    /// Added for a mount chosen by a value (`docs/design-units.md`, section 8): the number the
    /// instance reads to pick a candidate (over the host's facts and properties, as `when`), or
    /// the text it reads (`text_selector`). Both `None` for a plain slot.
    #[serde(default)]
    pub selector: Option<Expr>,
    #[serde(default)]
    pub text_selector: Option<TextId>,
    /// The candidates a value mount may show: one per value, each with its own proto and the names
    /// it maps at this instance. Empty for any other slot (`proto` is then the one it shows).
    #[serde(default)]
    pub choices: Vec<SlotChoice>,
    #[serde(default)]
    pub choice_set: Option<u32>,
    #[serde(default)]
    pub deferred: Option<crate::units::mount::DeferredMount>,
    /// What a prototype hides (`cut::Part`), made while its condition holds.
    #[serde(default)]
    pub part: bool,
}

/// One candidate of a mount chosen by a value (`LazySlot::choices`): the value that picks it, its
/// proto, and what it maps at this site (`LazySlot::row_*`'s lists, per candidate).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
#[serde(bound(deserialize = "'de: 'static"))]
pub struct SlotChoice {
    /// `Key` of the candidate: a number or a text (exactly one).
    pub key: crate::units::mount::KeyValue,
    /// The unit it is (so a hot reload can point this candidate at its new proto).
    pub unit: crate::units::UnitKey,
    /// Its name in the host (`as NAME`) and the row, when it is inside a `for`.
    pub name: String,
    pub row: Option<usize>,
    pub proto: u32,
    pub row_facts: Vec<(u32, u32)>,
    pub row_texts: Vec<(u32, u32)>,
    pub row_props: Vec<(u32, u32)>,
    pub row_images: Vec<(u32, u32)>,
    pub row_signals: Vec<(u32, u32)>,
    #[serde(default)]
    pub deferred: Option<crate::units::mount::DeferredMount>,

}

/// The instance of a unit a slot is (`LazySlot::instance`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct InstanceOf {
    /// The unit mounted.
    pub unit: crate::units::UnitKey,
    /// Its name in the host (`mount … as p7`), or a fresh one per site: what the logs say.
    pub name: String,
    /// The host row the site is in, when the mount is inside a `for` (one instance per row).
    pub row: Option<usize>,
}

impl LazySlot {
    /// What the run time logs say of it: `row 3`, `instance p7` or `part of row 3`.
    pub fn what(&self) -> String {
        let of = match &self.instance {
            None if !self.choices.is_empty() => format!("row {} (chosen by a value)", self.row_k),
            None => format!("row {}", self.row_k),
            Some(i) => match i.row {
                Some(r) => format!("instance {} in row {r}", i.name),
                None => format!("instance {}", i.name),
            },
        };
        if self.part { format!("part of {of}") } else { of }
    }

    pub fn at_choice(&self) -> Self {
        Self {
            row: false, present: None, row_scroll: None, row_at: None, row_in_view: None, row_seen: None,
            proto: self.proto, row_k: self.row_k, when: self.when.clone(),
            at_instr: self.at_instr, at_behavior: self.at_behavior, at_rule: self.at_rule,
            size_w: self.size_w, size_h: self.size_h, under: self.under.clone(),
            visible: self.visible.clone(), within: self.within, zblock: self.zblock,
            row_facts: Vec::new(), row_texts: Vec::new(), row_props: Vec::new(), row_images: Vec::new(),
            row_signals: Vec::new(), instance: None, selector: None, text_selector: None,
            choices: Vec::new(), choice_set: None, deferred: None, part: false,
        }
    }

    /// The slot as one candidate of a value mount sees it: its proto and the names it maps at this
    /// instance (`LazySlot::choices`). What `stamp_instance` reads, and what its logs call it.
    pub fn for_choice(&self, c: &SlotChoice) -> LazySlot {
        let mut s = self.at_choice();
        s.proto = c.proto;
        s.deferred = c.deferred;
        s.row_facts = c.row_facts.clone();
        s.row_texts = c.row_texts.clone();
        s.row_props = c.row_props.clone();
        s.row_images = c.row_images.clone();
        s.row_signals = c.row_signals.clone();
        s.instance = Some(Box::new(InstanceOf { unit: c.unit, name: c.name.clone(), row: c.row }));
        s
    }
}

/// Fixed-size storage slice inside `Scene`'s flat `Vec`s assigned to one instance of a prototype.
/// All instances of a given prototype have identical lengths in every range, enabling O(1)
/// free-list reuse with zero compaction.
#[derive(Clone, Debug)]
pub struct SlotBlock {
    pub instrs: Range<usize>,
    pub props: Range<usize>,
    pub behaviors: Range<usize>,
    pub zones: Range<usize>,
    pub rules: Range<usize>,
    pub zblocks: Range<usize>,
    pub zone_springs: Range<usize>,
    pub facts: Range<usize>,
    pub zparent_base: u32,
    pub copies_base: usize,
}

impl SlotBlock {
    /// See `rows_kept`.
    pub fn weight(&self) -> usize {
        self.instrs.len() + self.props.len() + self.behaviors.len()
    }
}

/// The ranges of the scene's lists that instances hold (`LazyRuntime::held_in`).
#[derive(Default)]
pub struct Held {
    pub instrs: Vec<Range<usize>>,
    pub behaviors: Vec<Range<usize>>,
    pub rules: Vec<Range<usize>>,
}

/// A freshly stamped (relocated) instance of a prototype, ready to write into a `SlotBlock`.
pub struct Stamped {
    pub instrs: Vec<Instr>,
    pub props: Vec<(&'static str, f32, Spring)>,
    pub behaviors: Vec<Behavior>,
    pub zones: Vec<Zone>,
    pub rules: Vec<Rule>,
    pub zblocks: Vec<ZBlock>,
    pub zone_springs: Vec<(ZoneId, PropId, PropId)>,
    pub facts: Vec<(&'static str, f32)>,
    /// Properties of the row (outside the block) and the spring the instance gives them.
    pub springs: Vec<(PropId, Spring)>,
}

// ── Runtime relocation (reusing `stamp::carry_name` and `stamp::Reloc`'s logic) ──

struct ProtoReloc<'a> {
    proto: &'a LazyProto,
    slot: &'a LazySlot,
    block: &'a SlotBlock,
    marks: [String; 4],
    counters: Arc<HashMap<String, (String, usize)>>,
    kids: HashMap<usize, (Kid, bool), std::hash::BuildHasherDefault<crate::scene::KeyHasher>>,
    /// Whether what was just copied names something that has another number in the copy: an
    /// expression that does not is the prototype's own, shared by its instances.
    moved: std::cell::Cell<bool>,
    named: HashMap<String, String>,
    /// Shaders given other numbers (`renumbered`): `(from, to)` sorted. Empty when stamping.
    shaders: Vec<(u32, u32)>,
}

impl<'a> ProtoReloc<'a> {
    fn new(proto: &'a LazyProto, slot: &'a LazySlot, block: &'a SlotBlock) -> Self {
        // A unit's instance is not carried to a row: its names keep the proto's marks (only the
        // counters' names move, to the instance's own `copies_base`).
        // (Track D: an instance's names are its own, `crate::units::instance_marks`: two instances
        // never share a zone's or a property's name.)
        let marks = match &slot.instance {
            Some(i) => crate::units::instance_marks(i),
            None => [
                format!("#{}{}", proto.row_var, proto.row_k),
                format!("{}.{}", proto.row_model, proto.row_k),
                format!("#{}{}", proto.row_var, slot.row_k),
                format!("{}.{}", proto.row_model, slot.row_k),
            ],
        };
        let counters = proto.counter_names().clone();
        ProtoReloc { proto, slot, block, marks, counters, kids: HashMap::default(), moved: Default::default(), named: HashMap::new(), shaders: Vec::new() }
    }

    fn name(&mut self, s: &str) -> String {
        if !s.contains(['#', '\u{b7}']) && !s.contains(self.marks[1].as_str()) {
            return s.to_owned();
        }
        if let Some(n) = self.named.get(s) {
            return n.clone();
        }
        // A name with its row's mark (or its instance's) is its own already: its numbers stay, and the
        // row has the same names whatever block it takes. (Names are never let go of: with the block's
        // number in each, going up and down a chat made new ones for every row and block that met.)
        let from = self.proto.src_copies;
        let mut n = crate::language::carry_name(s, &self.marks, &self.counters, from, from);
        if n == s {
            n = crate::language::carry_name(s, &self.marks, &self.counters, from, self.block.copies_base);
        }
        self.named.insert(s.to_owned(), n.clone());
        n
    }

    fn sname(&mut self, s: &'static str) -> &'static str {
        let n = self.name(s);
        if n == s { s } else { intern(&n) }
    }

    fn prop(&self, p: PropId) -> PropId {
        let to = self.prop_of(p);
        if to != p { self.moved.set(true); }
        to
    }

    fn prop_of(&self, p: PropId) -> PropId {
        if p == SIZE_W_PLACEHOLDER {
            return self.slot.size_w;
        }
        if p == SIZE_H_PLACEHOLDER {
            return self.slot.size_h;
        }
        if self.slot.instance.is_none() && p.0 & HOST_ID != 0 { return PropId(p.0 & !HOST_ID); }
        let x = p.0 as usize;
        let mine = x.checked_sub(self.proto.src_props).and_then(|k| match &self.proto.own {
            Some(own) => own.prop(k),
            None => (k < self.proto.props.len()).then_some(k),
        });
        if let Some(k) = mine {
            return PropId((k + self.block.props.start) as u32);
        }
        if let Ok(i) = self.slot.row_props.binary_search_by_key(&p.0, |&(a, _)| a) {
            return PropId(self.slot.row_props[i].1);
        }
        p
    }

    fn fact(&self, f: FactId) -> FactId {
        let to = self.fact_of(f);
        if to != f { self.moved.set(true); }
        to
    }

    fn fact_of(&self, f: FactId) -> FactId {
        if self.slot.instance.is_none() && f.0 & HOST_ID != 0 { return FactId(f.0 & !HOST_ID); }
        let x = f.0 as usize;
        let mine = x.checked_sub(self.proto.src_facts).and_then(|k| match &self.proto.own {
            Some(own) => own.fact(k),
            None => (k < self.proto.facts.len()).then_some(k),
        });
        if let Some(k) = mine {
            return FactId((k + self.block.facts.start) as u32);
        }
        if let Ok(i) = self.slot.row_facts.binary_search_by_key(&f.0, |&(a, _)| a) {
            return FactId(self.slot.row_facts[i].1);
        }
        f
    }

    fn text(&self, t: TextId) -> TextId {
        if let Ok(i) = self.slot.row_texts.binary_search_by_key(&t.0, |&(a, _)| a) {
            return TextId(self.slot.row_texts[i].1);
        }
        t
    }

    fn image(&self, i: ImageId) -> ImageId {
        if let Ok(k) = self.slot.row_images.binary_search_by_key(&i.0, |&(a, _)| a) {
            return ImageId(self.slot.row_images[k].1);
        }
        i
    }

    fn signal(&self, s: SignalId) -> SignalId {
        match self.slot.row_signals.binary_search_by_key(&s.0, |&(a, _)| a) {
            Ok(k) => SignalId(self.slot.row_signals[k].1),
            Err(_) => s,
        }
    }

    fn shader(&self, s: u32) -> u32 {
        match self.shaders.binary_search_by_key(&s, |&(a, _)| a) {
            Ok(k) => self.shaders[k].1,
            Err(_) => s,
        }
    }

    fn local_zone(&self, z: ZoneId) -> ZoneId {
        if self.slot.instance.is_none() && z.0 & HOST_ID != 0 { return ZoneId(z.0 & !HOST_ID); }
        let k = match &self.proto.own {
            Some(own) => own.zone(z.0).unwrap_or(u32::MAX >> 2),
            None => z.0,
        };
        ZoneId(self.block.zones.start as u32 + k)
    }

    /// The list a zone or a site is in: its own, or the one its slot is in.
    fn within(&self, z: Option<ZoneId>) -> Option<ZoneId> {
        z.filter(|z| z.0 & HOST_ID != 0 || self.proto.own.as_ref().is_none_or(|o| o.zone(z.0).is_some())).map(|z| self.local_zone(z)).or(self.slot.within)
    }

    fn local_instr(&self, k: usize) -> usize {
        self.block.instrs.start + self.proto.own.as_ref().map_or(k, |o| o.instr(k))
    }

    fn local_instrs(&self, r: &Range<usize>) -> Range<usize> {
        let start = self.local_instr(r.start);
        start..if r.is_empty() { start } else { self.local_instr(r.end - 1) + 1 }
    }

    /// The `z:` block a zone or a site is in: its own, or its slot's.
    fn zblock(&self, z: Option<u32>) -> Option<u32> {
        let mine = match &self.proto.own {
            Some(own) => z.and_then(|z| own.zblock(z)),
            None => z,
        };
        mine.map(|z| self.block.zblocks.start as u32 + z).or(self.slot.zblock)
    }

    fn zparent(&self, z: u32) -> u32 {
        if z >= self.proto.src_zparent {
            self.block.zparent_base + (z - self.proto.src_zparent)
        } else {
            z
        }
    }

    fn expr(&mut self, e: &Expr) -> Expr {
        use Expr::*;
        if let (Some(count), Gt(a, b), None) = (self.proto.row_count, e, &self.slot.instance) {
            let reads_count = matches!(&*a.get(), H(h) if *h == count);
            if reads_count && b.constant() == Some(self.proto.row_k as f32 + 0.5) {
                self.moved.set(true);
                return H(count).gt(K(self.slot.row_k as f32 + 0.5));
            }
        }
        match e {
            K(_) | Letter(_) | Payload => e.clone(),
            P(p) => P(self.prop(*p)),
            Vel(p) => Vel(self.prop(*p)),
            Target(p) => Target(self.prop(*p)),
            H(h) => H(self.fact(*h)),
            Add(a, b) => Add(self.kid(a), self.kid(b)),
            Sub(a, b) => Sub(self.kid(a), self.kid(b)),
            Mul(a, b) => Mul(self.kid(a), self.kid(b)),
            Div(a, b) => Div(self.kid(a), self.kid(b)),
            Min(a, b) => Min(self.kid(a), self.kid(b)),
            Max(a, b) => Max(self.kid(a), self.kid(b)),
            Abs(a) => Abs(self.kid(a)),
            Floor(a) => Floor(self.kid(a)),
            Sin(a) => Sin(self.kid(a)),
            Cos(a) => Cos(self.kid(a)),
            Ceil(a) => Ceil(self.kid(a)),
            Smoothstep(x, y, a) => Smoothstep(*x, *y, self.kid(a)),
            Mix(a, b, t) => Mix(self.kid(a), self.kid(b), self.kid(t)),
            Gt(a, b) => Gt(self.kid(a), self.kid(b)),
            And(a, b) => And(self.kid(a), self.kid(b)),
            Or(a, b) => Or(self.kid(a), self.kid(b)),
            Not(a) => Not(self.kid(a)),
            Un(f, a) => Un(*f, self.kid(a)),
            Bin(f, a, b) => Bin(*f, self.kid(a), self.kid(b)),
            Pick(i, o) => Pick(self.kid(i), o.iter().map(|x| self.expr(x)).collect()),
        }
    }

    fn kid(&mut self, k: &Kid) -> Kid {
        match k.get() {
            KidRef::Leaf(e) => match e {
                Expr::K(_) | Expr::Letter(_) | Expr::Payload => k.clone(),
                other => Kid::new(self.expr(&other)),
            },
            KidRef::Tree(e) => {
                let at = e as *const Expr as usize;
                if let Some((done, moved)) = self.kids.get(&at) {
                    if *moved { self.moved.set(true); }
                    return done.clone();
                }
                let before = self.moved.replace(false);
                let new = self.expr(e);
                let moved = self.moved.get();
                let new = if moved { Kid::new(new) } else { k.clone() };
                self.moved.set(before || moved);
                self.kids.insert(at, (new.clone(), moved));
                new
            }
        }
    }

    fn exprs(&mut self, v: &[Expr]) -> Vec<Expr> {
        v.iter().map(|e| self.expr(e)).collect()
    }
    fn point(&mut self, p: &Point) -> Point {
        (self.expr(&p.0), self.expr(&p.1))
    }
    fn kid_point(&mut self, p: &KidPoint) -> KidPoint {
        (self.kid(&p.0), self.kid(&p.1))
    }
    fn color(&mut self, c: &Color) -> Color {
        [self.kid(&c[0]), self.kid(&c[1]), self.kid(&c[2])]
    }
    fn opt(&mut self, e: &Option<Expr>) -> Option<Expr> {
        e.as_ref().map(|e| self.expr(e))
    }
    fn opt_box(&mut self, e: &Option<Box<Expr>>) -> Option<Box<Expr>> {
        e.as_ref().map(|e| Box::new(self.expr(e)))
    }
    fn opt_kid(&mut self, e: &Option<Kid>) -> Option<Kid> {
        e.as_ref().map(|e| self.kid(e))
    }
    fn opt_color(&mut self, c: &Option<Color>) -> Option<Color> {
        c.as_ref().map(|c| self.color(c))
    }

    fn shape(&mut self, s: &Shape) -> Shape {
        match s {
            Shape::Ellipse { center, radius, scale } => Shape::Ellipse { center: self.kid_point(center), radius: self.kid(radius), scale: self.kid_point(scale) },
            Shape::Rect { center, half_size, radius } => Shape::Rect { center: self.kid_point(center), half_size: self.kid_point(half_size), radius: self.kid(radius) },
            Shape::Arc { center, radius, opening, thickness } => Shape::Arc { center: self.kid_point(center), radius: self.kid(radius), opening: self.kid(opening), thickness: self.kid(thickness) },
            Shape::Segment { from, to, thickness } => Shape::Segment { from: self.kid_point(from), to: self.kid_point(to), thickness: self.kid(thickness) },
            Shape::Rotated(s, a) => Shape::Rotated(Box::new(self.shape(s)), self.kid(a)),
            Shape::Stroke(s, w) => Shape::Stroke(Box::new(self.shape(s)), self.kid(w)),
            Shape::Stepped(s, n) => Shape::Stepped(Box::new(self.shape(s)), self.kid(n)),
            Shape::Path { origin, steps, closed, starts_on_first } => Shape::Path { origin: self.kid_point(origin), steps: steps.iter().map(|x| self.step(x)).collect(), closed: *closed, starts_on_first: *starts_on_first },
        }
    }

    fn step(&mut self, s: &PathStep) -> PathStep {
        match s {
            PathStep::Line(p) => PathStep::Line(self.point(p)),
            PathStep::Curve { via, to } => PathStep::Curve { via: self.point(via), to: self.point(to) },
            PathStep::Only { when, step } => PathStep::Only { when: self.expr(when), step: Box::new(self.step(step)) },
        }
    }

    fn transform(&mut self, t: &Transform) -> Transform {
        Transform { pivot: self.kid_point(&t.pivot), rotate: self.kid(&t.rotate), scale: self.kid_point(&t.scale), translate: self.kid_point(&t.translate) }
    }

    fn shadow(&mut self, s: &Shadow) -> Shadow {
        Shadow { offset: self.point(&s.offset), blur: self.expr(&s.blur), alpha: self.expr(&s.alpha), color: self.opt_color(&s.color) }
    }

    fn glass(&mut self, g: &Glass) -> Glass {
        Glass {
            amount: self.expr(&g.amount),
            lens: self.expr(&g.lens),
            shine: g.shine.as_ref().map(|(a, b)| (self.expr(a), self.expr(b))),
            refraction: self.expr(&g.refraction),
            dispersion: self.expr(&g.dispersion),
            dome: self.expr(&g.dome),
            ripple: self.expr(&g.ripple),
            frost: self.expr(&g.frost),
            smoke: self.expr(&g.smoke),
            milk: self.expr(&g.milk),
            tint: self.expr(&g.tint),
            vivid: self.expr(&g.vivid),
            mirror: self.expr(&g.mirror),
            highlight: self.expr(&g.highlight),
        }
    }

    fn paint(&mut self, p: &Paint) -> Paint {
        match p {
            Paint::Color(c) => Paint::Color(self.color(c)),
            Paint::Gradient { radial, from, to, stops } => Paint::Gradient {
                radial: *radial,
                from: self.point(from).into(),
                to: self.point(to).into(),
                stops: stops.iter().map(|(e, c)| (self.expr(e), self.color(c))).collect(),
            },
        }
    }

    fn content(&mut self, c: &Content) -> Content {
        match c {
            Content::Literal(s) => Content::Literal(s.clone()),
            Content::Number(e, d, s) => Content::Number(self.expr(e), *d, s.clone()),
            Content::Live(t) => Content::Live(self.text(*t)),
            Content::Template(p) => Content::Template(self.pieces(p)),
            Content::Translated { locale, versions } => Content::Translated { locale: self.fact(*locale), versions: versions.iter().map(|v| self.content(v)).collect() },
            Content::Pick(e, v) => Content::Pick(self.expr(e), v.iter().map(|x| self.content(x)).collect()),
        }
    }

    fn pieces(&mut self, p: &[Piece]) -> Vec<Piece> {
        p.iter()
            .map(|x| match x {
                Piece::Literal(s) => Piece::Literal(s.clone()),
                Piece::Live(t, c) => Piece::Live(self.text(*t), *c),
                Piece::Number(e, d) => Piece::Number(self.expr(e), *d),
                Piece::TimeSpan(e) => Piece::TimeSpan(self.expr(e)),
                Piece::Name(e, n) => Piece::Name(self.expr(e), n.clone()),
                Piece::Optional(i) => Piece::Optional(self.pieces(i)),
                Piece::Same(a, b) => Piece::Same(self.pieces(a), self.pieces(b)),
                Piece::Span(i) => Piece::Span(self.pieces(i)),
                Piece::Empty => Piece::Empty,
                Piece::Pick(e, ids, c) => Piece::Pick(self.expr(e), ids.iter().map(|t| self.text(*t)).collect(), *c),
            })
            .collect()
    }

    fn style(&mut self, s: &Style) -> Style {
        Style {
            family: s.family,
            px: s.px,
            weight: s.weight,
            color: self.color(&s.color),
            line_height: s.line_height,
            align: s.align,
            max_lines: s.max_lines,
            markdown: s.markdown,
            tight: s.tight,
            size: self.opt(&s.size),
            size_exact: s.size_exact,
            weight_exact: s.weight_exact,
            weight_of: self.opt(&s.weight_of),
            lines_of: self.opt(&s.lines_of),
            family_from: s.family_from.map(|t| self.text(t)),
            marks: s.marks.iter().map(|m| TextMark { from: self.expr(&m.from), to: self.expr(&m.to), color: self.opt_color(&m.color), look: m.look }).collect(),
            markdown_colors: s.markdown_colors.as_ref().map(|c| {
                let mut out: [Option<Color>; 5] = Default::default();
                for (k, x) in c.iter().enumerate() {
                    out[k] = self.opt_color(x);
                }
                Box::new(out)
            }),
            images: s.images,
            code_block: s.code_block.as_ref().map(|c| Box::new(self.color(c))),
            paragraph: s.paragraph,
            list_indent: s.list_indent,
        }
    }

    /// A text's style: the one it has, shared, unless something in it is the row's own.
    fn shared_style(&mut self, s: &Arc<Style>) -> Arc<Style> {
        let before = self.moved.replace(false);
        let new = self.style(s);
        let moved = self.moved.get() || new.family_from != s.family_from;
        self.moved.set(before || moved);
        if moved { Arc::new(new) } else { s.clone() }
    }

    fn instr(&mut self, i: &Instr) -> Instr {
        match i {
            Instr::Group { shadow } => Instr::Group { shadow: shadow.as_ref().map(|s| Box::new(self.shadow(s))) },
            Instr::Shape { shape, fusion, show } => Instr::Shape { shape: Box::new(self.shape(shape)), fusion: self.expr(fusion), show: show.as_ref().map(|s| Box::new(self.expr(s))) },
            Instr::Fill { paint, alpha, rim, light, border, glass_spec } => Instr::Fill {
                paint: Box::new(self.paint(paint)),
                alpha: self.kid(alpha),
                rim: self.kid(rim),
                light: light.as_ref().map(|l| Box::new(Light { amount: l.amount, from_y: self.expr(&l.from_y), height: l.height })),
                border: border.as_ref().map(|b| Box::new((self.expr(&b.0), self.color(&b.1), self.expr(&b.2)))),
                glass_spec: glass_spec.as_ref().map(|g| Box::new(self.glass(g))),
            },
            Instr::Clip(c) => Instr::Clip(c.as_ref().map(|c| Box::new((self.shape(&c.0), c.1)))),
            Instr::Transform(t) => Instr::Transform(t.as_ref().map(|t| self.transform(t))),
            Instr::Opacity(o) => Instr::Opacity(self.opt(o)),
            Instr::Particles(p) => Instr::Particles(Box::new(Particles {
                at: self.point(&p.at),
                area: self.point(&p.area),
                count: p.count,
                life: (self.expr(&p.life.0), self.expr(&p.life.1)),
                speed: (self.expr(&p.speed.0), self.expr(&p.speed.1)),
                direction: self.expr(&p.direction),
                spread: self.expr(&p.spread),
                gravity: self.point(&p.gravity),
                drag: self.expr(&p.drag),
                size: (self.expr(&p.size.0), self.expr(&p.size.1)),
                colors: (self.color(&p.colors.0), self.color(&p.colors.1)),
                opacity: (self.expr(&p.opacity.0), self.expr(&p.opacity.1)),
                shape: p.shape,
                emit: self.expr(&p.emit),
                burst: p.burst.map(|s| self.signal(s)),
                alpha: self.expr(&p.alpha),
            })),
            Instr::TextFx(f) => Instr::TextFx(Box::new(TextFx {
                gradient: f.gradient.as_ref().map(|g| self.paint(g)),
                outline: f.outline.as_ref().map(|(e, c)| (self.expr(e), self.color(c))),
                shadow: f.shadow.as_ref().map(|s| self.shadow(s)),
                letter_move: f.letter_move.as_ref().map(|p| self.point(p)),
                letter_opacity: self.opt(&f.letter_opacity),
                letter_scale: self.opt(&f.letter_scale),
            })),
            Instr::Selectable(c) => Instr::Selectable(Box::new(self.color(c))),
            Instr::Effect(x) => Instr::Effect(Box::new(Effects {
                alpha: self.expr(&x.alpha),
                blur: self.opt(&x.blur),
                glow: x.glow.as_ref().map(|(a, b, c)| (self.expr(a), self.expr(b), self.opt_color(c))),
                saturation: self.opt(&x.saturation),
                brightness: self.opt(&x.brightness),
                contrast: self.opt(&x.contrast),
                hue: self.opt(&x.hue),
                mask: x.mask.as_ref().map(|m| match m {
                    Mask::Linear(a, b) => Mask::Linear(self.point(a), self.point(b)),
                    Mask::Radial(a, b, c) => Mask::Radial(self.point(a), self.expr(b), self.expr(c)),
                }),
                mode: x.mode,
                shader: x.shader.as_ref().map(|s| GroupShader { shader: self.shader(s.shader), values: self.exprs(&s.values), time: self.opt(&s.time), on: self.opt(&s.on) }),
                pixel: x.pixel.as_ref().map(|p| Box::new(PixelArt { cell: self.expr(&p.cell), size: self.point(&p.size), outline: self.opt_color(&p.outline), levels: self.opt(&p.levels) })),
            })),
            Instr::Fade(e) => Instr::Fade(self.expr(e)),
            Instr::Solid { shape, color, alpha, glass_spec } => Instr::Solid {
                shape: Box::new(self.shape(shape)),
                color: self.color(color),
                alpha: self.kid(alpha),
                glass_spec: glass_spec.as_ref().map(|g| Box::new(self.glass(g))),
            },
            Instr::Shader(s) => Instr::Shader(Box::new(ShaderInstr {
                shader: self.shader(s.shader),
                target: (self.expr(&s.target.0), self.expr(&s.target.1), self.expr(&s.target.2), self.expr(&s.target.3)),
                corner: self.expr(&s.corner),
                steps: self.expr(&s.steps),
                alpha: self.expr(&s.alpha),
                values: self.exprs(&s.values),
                colors: s.colors.iter().map(|c| self.color(c)).collect(),
                time: self.opt(&s.time),
                pointer: s.pointer.as_ref().map(|p| Box::new(self.point(p))),
                behind: s.behind,
            })),
            Instr::Text { content, at, anchor, width, style, alpha, measure } => Instr::Text {
                content: Box::new(self.content(content)),
                at: Box::new(self.point(at)),
                anchor: *anchor,
                width: self.opt_kid(width),
                style: self.shared_style(style),
                alpha: self.kid(alpha),
                measure: measure.map(|(a, b)| (self.prop(a), self.prop(b))),
            },
            Instr::Field(f) => Instr::Field(Box::new(FieldInstr {
                text: self.text(f.text),
                zone: self.sname(f.zone),
                at: self.point(&f.at),
                width: self.expr(&f.width),
                style: self.shared_style(&f.style),
                alpha: self.expr(&f.alpha),
                placeholder: Box::new(self.content(&f.placeholder)),
                selection: Box::new(self.color(&f.selection)),
                secret: f.secret,
                passive: f.passive,
                lines: f.lines,
                height: self.opt(&f.height),
                send: self.expr(&f.send),
                mentions: f.mentions.as_ref().map(|m| Box::new((self.color(&m.0), self.opt_color(&m.1)))),
                paste_to_logic: f.paste_to_logic,
                caret: f.caret.as_ref().map(|k| Box::new(Caret { block: k.block, color: self.opt_color(&k.color) })),
            })),
            Instr::Image { image, target, alpha, tint, cell, fit } => Instr::Image {
                image: self.image(*image),
                target: Box::new((self.expr(&target.0), self.expr(&target.1), self.expr(&target.2), self.expr(&target.3))),
                alpha: self.expr(alpha),
                tint: tint.as_ref().map(|c| Box::new(self.color(c))),
                cell: cell.as_ref().map(|c| Box::new((self.expr(&c.0), self.expr(&c.1), self.expr(&c.2)))),
                fit: *fit,
            },
            Instr::Html(h) => Instr::Html(Box::new(HtmlInstr {
                image: self.image(h.image),
                target: (self.expr(&h.target.0), self.expr(&h.target.1), self.expr(&h.target.2), self.expr(&h.target.3)),
                alpha: self.expr(&h.alpha),
                measure: h.measure.map(|(a, b, c)| (self.prop(a), self.prop(b), self.prop(c))),
                style: h.style.as_ref().map(|c| Box::new(self.content(c))),
                copy: h.copy,
            })),
            Instr::Window { .. } | Instr::Terminal(_) => i.clone(),
        }
    }

    fn behavior(&mut self, b: &Behavior) -> Behavior {
        match b {
            Behavior::Blink { prop, every, duration } => Behavior::Blink { prop: self.prop(*prop), every: *every, duration: *duration },
            Behavior::Wave { prop, frequency, amplitude } => Behavior::Wave { prop: self.prop(*prop), frequency: *frequency, amplitude: self.expr(amplitude).into() },
            Behavior::Follow { prop, to } => Behavior::Follow { prop: self.prop(*prop), to: self.expr(to) },
            Behavior::Bind { prop, to } => Behavior::Bind { prop: self.prop(*prop), to: self.expr(to) },
            Behavior::Sort { keys, ord, pos } => Behavior::Sort {
                keys: keys.iter().map(|k| self.exprs(k)).collect(),
                ord: ord.iter().map(|p| self.prop(*p)).collect(),
                pos: pos.iter().map(|p| self.prop(*p)).collect(),
            },
            Behavior::Places { places, lengths, start, at } => Behavior::Places {
                places: self.exprs(places).into(),
                lengths: self.exprs(lengths).into(),
                start: self.expr(start).into(),
                at: at.iter().map(|p| self.prop(*p)).collect(),
            },
            Behavior::Keep { scroll, starts, lengths, until, pinned } => Behavior::Keep {
                scroll: self.prop(*scroll),
                starts: self.exprs(starts).into(),
                lengths: self.exprs(lengths).into(),
                until: self.expr(until).into(),
                pinned: pinned.map(|f| self.fact(f)),
            },
            Behavior::Stick { scroll, until, pinned, shown } => Behavior::Stick {
                scroll: self.prop(*scroll),
                until: self.expr(until).into(),
                pinned: self.fact(*pinned),
                shown: self.expr(shown).into(),
            },
            Behavior::Advance { prop, per_second } => Behavior::Advance { prop: self.prop(*prop), per_second: self.expr(per_second) },
            Behavior::Gaze { x, y, center, reach, distance, rest } => Behavior::Gaze {
                x: self.prop(*x),
                y: self.prop(*y),
                center: self.point(center).into(),
                reach: *reach,
                distance: *distance,
                rest: self.point(rest).into(),
            },
        }
    }

    fn told(&mut self, t: &Told) -> Told {
        Told {
            role: t.role,
            value: t.value.as_ref().map(|v| match v {
                Said::Text(c) => Said::Text(self.content(c)),
                Said::Number(e) => Said::Number(self.expr(e)),
            }),
            checked: self.opt(&t.checked),
            selected: self.opt(&t.selected),
        }
    }

    fn zone(&mut self, z: &Zone) -> Zone {
        let mut under = self.slot.under.clone();
        under.extend(z.under.iter().map(|t| self.transform(t)));
        let local_active = self.expr(&z.active);
        let active = match &self.slot.visible {
            Some(v) => v.clone() * local_active,
            None => local_active,
        };
        Zone {
            id: self.sname(z.id),
            shape: self.shape(&z.shape),
            active,
            cursor: z.cursor,
            under: Arc::new(under),
            at: self.local_instr(z.at),
            zblock: self.zblock(z.zblock),
            label: z.label.as_ref().map(|c| Box::new(self.content(c))),
            reach: z.reach,
            scrolls: z.scrolls.map(|p| self.prop(p)),
            sideways: z.sideways,
            within: self.within(z.within),
            line: z.line,
            rare: z.rare.as_ref().map(|r| {
                Box::new(ZoneRare {
                    cursor_when: self.opt(&r.cursor_when),
                    carries: r.carries.as_ref().map(|c| self.content(c)),
                    carry_icon: r.carry_icon.as_ref().map(|c| self.content(c)),
                    told: r.told.as_ref().map(|t| Box::new(self.told(t))),
                    handle: r.handle.as_ref().map(|h| Box::new(Handle { window: self.expr(&h.window), edges: h.edges })),
                    yields: self.opt(&r.yields),
                })
            }),
        }
    }

    fn trigger(&mut self, t: &Trigger) -> Trigger {
        match t {
            Trigger::Enter(z) => Trigger::Enter(self.local_zone(*z)),
            Trigger::Leave(z) => Trigger::Leave(self.local_zone(*z)),
            Trigger::Press(z) => Trigger::Press(self.local_zone(*z)),
            Trigger::Double(z) => Trigger::Double(self.local_zone(*z)),
            Trigger::Grab(z) => Trigger::Grab(self.local_zone(*z)),
            Trigger::PressWith(z, b) => Trigger::PressWith(self.local_zone(*z), *b),
            Trigger::Release(z) => Trigger::Release(self.local_zone(*z)),
            Trigger::Wheel(z) => Trigger::Wheel(self.local_zone(*z)),
            Trigger::Pinch(z) => Trigger::Pinch(self.local_zone(*z)),
            Trigger::Drag(z) => Trigger::Drag(self.local_zone(*z)),
            Trigger::Throw(z) => Trigger::Throw(self.local_zone(*z)),
            Trigger::Hold { zone, duration } => Trigger::Hold { zone: self.local_zone(*zone), duration: *duration },
            Trigger::Key(k) => Trigger::Key(k.clone()),
            Trigger::KeyUp(k) => Trigger::KeyUp(k.clone()),
            Trigger::Submit(t) => Trigger::Submit(self.text(*t)),
            Trigger::FocusGained => Trigger::FocusGained,
            Trigger::FocusLost => Trigger::FocusLost,
            Trigger::Receive(z) => Trigger::Receive(self.local_zone(*z)),
            Trigger::Carry(z) => Trigger::Carry(self.local_zone(*z)),
            Trigger::Above { zone, also, duration } => Trigger::Above { zone: self.local_zone(*zone), also: also.iter().map(|z| self.local_zone(*z)).collect(), duration: *duration },
            Trigger::Away { zone, also, duration } => Trigger::Away { zone: self.local_zone(*zone), also: also.iter().map(|z| self.local_zone(*z)).collect(), duration: *duration },
            Trigger::Idle { duration, during } => Trigger::Idle { duration: *duration, during: self.expr(during) },
            Trigger::Every { between, during } => Trigger::Every { between: *between, during: self.expr(during) },
            Trigger::Change(e) => Trigger::Change(self.expr(e)),
            Trigger::Still { value, duration } => Trigger::Still { value: self.expr(value), duration: *duration },
            Trigger::On(s) => Trigger::On(self.signal(*s)),
        }
    }

    fn effect(&mut self, e: &Effect) -> Effect {
        match e {
            Effect::Animate(t) => Effect::Animate(Transition { prop: self.prop(t.prop), to: self.expr(&t.to), spring: t.spring, delay: t.delay }),
            Effect::Fact(f, v) => Effect::Fact(self.fact(*f), self.expr(v)),
            Effect::FactAt(fs, i, v) => Effect::FactAt(fs.iter().map(|f| self.fact(*f)).collect(), self.expr(i).into(), self.expr(v).into()),
            Effect::Toggle(f) => Effect::Toggle(self.fact(*f)),
            Effect::Signal(s, v) => Effect::Signal(self.signal(*s), self.opt(v)),
            Effect::SignalWith(s, vs) => Effect::SignalWith(self.signal(*s), vs.iter().map(|(n, v)| (*n, self.expr(v))).collect()),
            Effect::Impulse(p, v) => Effect::Impulse(self.prop(*p), self.expr(v)),
            Effect::Fling { prop, row, until, pinned } => Effect::Fling { prop: self.prop(*prop), row: *row, until: self.expr(until), pinned: pinned.map(|f| self.fact(f)) },
            Effect::Halt { prop, until, pinned } => Effect::Halt { prop: self.prop(*prop), until: self.expr(until), pinned: pinned.map(|f| self.fact(f)) },
            Effect::Ripple(z) => Effect::Ripple(self.local_zone(*z)),
            Effect::Gesture(g) => Effect::Gesture(*g),
            Effect::FocusField(t) => Effect::FocusField(t.map(|t| self.text(t))),
            Effect::FocusTerminal(s) => Effect::FocusTerminal(s),
            Effect::Quit => Effect::Quit,
            Effect::OwnWindow(w) => Effect::OwnWindow(*w),
            Effect::Text(t, v) => Effect::Text(
                self.text(*t),
                match v {
                    TextValue::Words(w) => TextValue::Words(w.clone()),
                    TextValue::Of(o) => TextValue::Of(self.text(*o)),
                },
            ),
            Effect::Window(a, v) => Effect::Window(*a, self.expr(v)),
            Effect::Launch(c) => Effect::Launch(self.content(c).into()),
            Effect::Dock(a, b, d) => Effect::Dock(self.expr(a), self.opt_box(b), *d),
            Effect::WindowTo(a, b) => Effect::WindowTo(self.expr(a), self.expr(b).into()),
            Effect::WindowSwap(a, b) => Effect::WindowSwap(self.expr(a), self.expr(b).into()),
            Effect::Accept(a) => Effect::Accept(self.expr(a)),
            Effect::Workspace(a, b) => Effect::Workspace(self.expr(a), self.opt_box(b)),
            Effect::WindowToWorkspace(a, b, c) => Effect::WindowToWorkspace(self.expr(a), self.expr(b).into(), self.opt_box(c)),
            Effect::WindowAside(a) => Effect::WindowAside(self.expr(a)),
            Effect::WorkspaceTo(a, b, c) => Effect::WorkspaceTo(self.expr(a), self.opt_box(b), self.expr(c).into()),
            Effect::WorkspaceClose(a, b) => Effect::WorkspaceClose(self.expr(a), self.opt_box(b)),
            Effect::Pick(p) => Effect::Pick(p.as_ref().map(|(w, e)| (*w, self.expr(e)))),
        }
    }

    fn rule(&mut self, r: &Rule) -> Rule {
        Rule {
            when: self.trigger(&r.when),
            guard: self.opt(&r.guard),
            effects: r.effects.iter().map(|e| self.effect(e)).collect(),
        }
    }

    fn child(&mut self, template: &LazySlot, inner: Option<&LazyProto>) -> LazySlot {
        if template.instance.is_some() || !template.choices.is_empty() {
            if self.slot.instance.is_some() {
                return self.unit_site(template);
            }
        }
        let mut s = template.clone();
        s.row_k = self.slot.row_k;
        if let Some(p) = inner {
            s.row_facts = p.ext_facts.iter().map(|(f, _)| (f.0, self.fact(*f).0)).collect();
            s.row_texts = p.ext_texts.iter().map(|(t, _)| (t.0, self.text(*t).0)).collect();
            s.row_props = p.ext_props.iter().map(|(q, _)| (q.0, self.prop(*q).0)).collect();
            s.row_images = p.ext_images.iter().map(|(i, _)| (i.0, self.image(*i).0)).collect();
        }
        s.at_instr += self.block.instrs.start;
        s.at_behavior += self.block.behaviors.start;
        s.at_rule += self.block.rules.start;
        s.size_w = self.prop(s.size_w);
        s.size_h = self.prop(s.size_h);
        s.when = self.expr(&s.when);
        s.selector = self.opt(&s.selector);
        s.text_selector = s.text_selector.map(|t| self.text(t));
        s.under = self.slot.under.iter().cloned().chain(template.under.iter().map(|t| self.transform(t))).collect();
        s.visible = match (self.slot.visible.clone(), self.opt(&s.visible)) {
            (Some(a), Some(b)) => Some(a * b),
            (a, b) => a.or(b),
        };
        s.within = self.within(s.within);
        s.zblock = self.zblock(s.zblock);
        if let Some(i) = &mut s.instance { i.row = Some(s.row_k); }
        for c in &mut s.choices { c.row = Some(s.row_k); }
        s
    }

    /// A site of a unit mounted inside this unit's instance (`UnitProto::nested`): what it maps of the
    /// inner unit's names to the outer one's own or outside numbers, made this instance's; it is there
    /// while the instance is (its `when` and the instance's); its name is under the instance's
    /// (`P.F`, `P@2.F`), so two instances' inner ones never share a zone's or a property's name.
    fn unit_site(&mut self, template: &LazySlot) -> LazySlot {
        let mut s = template.clone();
        s.row_k = self.slot.row_k;
        let maps = |r: &mut Self, f: &[(u32, u32)], t: &[(u32, u32)], p: &[(u32, u32)], i: &[(u32, u32)], g: &[(u32, u32)]| {
            let sorted = |mut v: Vec<(u32, u32)>| {
                v.sort_unstable();
                v
            };
            (
                sorted(f.iter().map(|&(a, b)| (a, r.fact(FactId(b)).0)).collect()),
                sorted(t.iter().map(|&(a, b)| (a, if b & crate::units::INNER_OWN != 0 { b } else { r.text(TextId(b)).0 })).collect()),
                sorted(p.iter().map(|&(a, b)| (a, r.prop(PropId(b)).0)).collect()),
                sorted(i.iter().map(|&(a, b)| (a, if b & crate::units::INNER_OWN != 0 { b } else { r.image(ImageId(b)).0 })).collect()),
                sorted(g.iter().map(|&(a, b)| (a, r.signal(SignalId(b)).0)).collect()),
            )
        };
        (s.row_facts, s.row_texts, s.row_props, s.row_images, s.row_signals) = maps(self, &template.row_facts, &template.row_texts, &template.row_props, &template.row_images, &template.row_signals);
        for c in &mut s.choices {
            (c.row_facts, c.row_texts, c.row_props, c.row_images, c.row_signals) = maps(self, &c.row_facts, &c.row_texts, &c.row_props, &c.row_images, &c.row_signals);
        }
        s.at_instr += self.block.instrs.start;
        s.at_behavior += self.block.behaviors.start;
        s.at_rule += self.block.rules.start;
        s.size_w = self.prop(s.size_w);
        s.size_h = self.prop(s.size_h);
        s.when = self.expr(&s.when) * self.slot.when.clone();
        s.selector = self.opt(&s.selector);
        s.text_selector = s.text_selector.map(|t| self.text(t));
        s.under = self.slot.under.iter().cloned().chain(template.under.iter().map(|t| self.transform(t))).collect();
        s.visible = match (self.slot.visible.clone(), self.opt(&s.visible)) {
            (Some(a), Some(b)) => Some(a * b),
            (a, b) => a.or(b),
        };
        s.within = self.within(s.within);
        s.zblock = self.zblock(s.zblock);
        let outer = self.slot.instance.as_ref().map(|i| match i.row {
            Some(r) => format!("{}@{r}", i.name),
            None => i.name.clone(),
        });
        if let Some(outer) = outer {
            if let Some(i) = &mut s.instance {
                i.name = format!("{outer}.{}", i.name);
            }
            for c in &mut s.choices {
                c.name = format!("{outer}.{}", c.name);
            }
        }
        s
    }

    /// The slot of what this instance hides: everything it names of the instance is given to it by
    /// its number in the whole prototype, so a part inside finds it there in its turn.
    fn part(&mut self, part: &cut::Part, proto: u32, when: Expr) -> LazySlot {
        let mut s = self.slot.at_choice();
        s.part = true;
        s.proto = proto;
        s.when = when;
        s.at_instr = self.block.instrs.start + part.at_instr;
        s.within = self.within(part.within);
        s.zblock = self.zblock(part.zblock);
        let other = |v: &[u32], to: &dyn Fn(u32) -> u32| v.iter().map(|k| (*k, to(*k))).filter(|(a, b)| a != b).collect();
        s.row_props = other(&part.up_props, &|k| self.prop(PropId(k)).0);
        s.row_facts = other(&part.up_facts, &|k| self.fact(FactId(k)).0);
        s.row_texts = other(&part.up_texts, &|k| self.text(TextId(k)).0);
        s.row_images = other(&part.up_images, &|k| self.image(ImageId(k)).0);
        s.row_signals = self.slot.row_signals.clone();
        s.instance = self.slot.instance.clone();
        s
    }

    fn stamp(mut self) -> Stamped {
        let instrs = self.proto.instrs.iter().map(|i| self.instr(i)).collect();
        let props = self.proto.props.iter().map(|(n, v, s)| (self.sname(n), *v, *s)).collect();
        let behaviors = self.proto.behaviors.iter().map(|b| self.behavior(b)).collect();
        let zones = self.proto.zones.iter().map(|z| self.zone(z)).collect();
        let rules = self.proto.rules.iter().map(|r| self.rule(r)).collect();
        let zblocks = self
            .proto
            .zblocks
            .iter()
            .map(|z| ZBlock { range: self.local_instrs(&z.range), z: self.expr(&z.z), parent: self.zparent(z.parent) })
            .collect();
        let zone_springs = self.proto.zone_springs.iter().map(|(z, h, p)| (self.local_zone(*z), self.prop(*h), self.prop(*p))).collect();
        let facts = self.proto.facts.iter().map(|(n, v)| (self.sname(n), *v)).collect();
        let springs = self.proto.springs.iter().map(|(p, s)| (self.prop(*p), *s)).collect();
        Stamped { instrs, props, behaviors, zones, rules, zblocks, zone_springs, facts, springs }
    }
}

/// What the render notes of an instance when it is stamped, worked out once per prototype in its own
/// numbers: for each behavior that is worked out again when something it reads moves, what that is
/// (`Readers`); and what its zones and rules name, and what feeds what (`Onlookers`).
#[derive(Default)]
pub struct Reads {
    /// `(place of the behavior, facts, properties)`.
    pub behaviors: Vec<(u32, Vec<u32>, Vec<u32>)>,
    /// Properties named outside the drawing and the behaviors: all the time, and only when a rule fires.
    pub named: Vec<u32>,
    pub named_firing: Vec<u32>,
    /// `(read, written)`.
    pub feeds: Vec<(u32, u32)>,
}

/// `Reads` in the numbers of the instance of `proto` at `slot` in `block`.
pub fn reads_of_instance(reads: &Reads, proto: &LazyProto, slot: &LazySlot, block: &SlotBlock) -> Reads {
    let r = ProtoReloc::new(proto, slot, block);
    let prop = |p: &u32| r.prop(PropId(*p)).0;
    let fact = |f: &u32| r.fact(FactId(*f)).0;
    let once = |mut v: Vec<u32>| { v.sort_unstable(); v.dedup(); v };
    let mut named: Vec<u32> = reads.named.iter().map(prop).collect();
    // A zone is under what its slot is under, and there while it is.
    let mut around = IdCollector::default();
    if !proto.zones.is_empty() {
        for t in &slot.under { around.transform(t); }
        around.opt(&slot.visible);
    }
    named.extend(around.props);
    Reads {
        behaviors: reads.behaviors.iter().map(|(k, f, p)| (*k, once(f.iter().map(fact).collect()), once(p.iter().map(prop).collect()))).collect(),
        named: once(named),
        named_firing: once(reads.named_firing.iter().map(prop).collect()),
        feeds: reads.feeds.iter().map(|(a, b)| (prop(a), prop(b))).filter(|(a, b)| a != b).collect(),
    }
}

/// Stamp `proto` for `slot` into the storage slice `block`.
pub fn stamp_instance(proto: &LazyProto, slot: &LazySlot, block: &SlotBlock) -> Stamped {
    ProtoReloc::new(proto, slot, block).stamp()
}

/// New numbers for a proto's ids (`renumbered`): what a unit compiled alone is given so that it
/// is closed (`crate::units`, `docs/design-units.md` §4). Each map is `(old, new)`; an id in no map
/// and not local keeps its number.
#[derive(Default, Debug)]
pub struct Renumber {
    /// Where its own properties and facts (`src_props..`, `src_facts..`) start after.
    pub props_at: usize,
    pub facts_at: usize,
    pub props: Vec<(u32, u32)>,
    pub facts: Vec<(u32, u32)>,
    pub texts: Vec<(u32, u32)>,
    pub images: Vec<(u32, u32)>,
    pub signals: Vec<(u32, u32)>,
    pub shaders: Vec<(u32, u32)>,
    /// Where the unit's measured size goes when it is spliced into another one (a unit mounted
    /// inside a unit, `docs/design-units.md` 7.2): the outer prototype's properties.
    pub size_w: Option<u32>,
    pub size_h: Option<u32>,
}

/// `proto` with its ids renumbered by `r` (its own properties and facts moved to `r.props_at`/
/// `r.facts_at`, everything else by the maps): the same relocation as an instance's stamping, with
/// nothing of a row or a site. Names, zones, instructions and `z:` parents keep theirs.
pub fn renumbered(proto: &LazyProto, r: &Renumber) -> LazyProto {
    // (One that was cut is renumbered whole, and cut again by whoever asks.)
    let proto = proto.whole.as_deref().unwrap_or(proto);
    let sorted = |v: &[(u32, u32)]| {
        let mut v = v.to_vec();
        v.sort_unstable();
        v
    };
    let slot = LazySlot {
        row: false, present: None, row_scroll: None, row_at: None, row_in_view: None, row_seen: None,
        proto: 0,
        row_k: proto.row_k,
        when: Expr::K(1.0),
        at_instr: 0,
        at_behavior: 0,
        at_rule: 0,
        size_w: r.size_w.map(PropId).unwrap_or(SIZE_W_PLACEHOLDER),
        size_h: r.size_h.map(PropId).unwrap_or(SIZE_H_PLACEHOLDER),
        under: Vec::new(),
        visible: None,
        within: None,
        zblock: None,
        row_facts: sorted(&r.facts),
        row_texts: sorted(&r.texts),
        row_props: sorted(&r.props),
        row_images: sorted(&r.images),
        row_signals: sorted(&r.signals),
        instance: Some(Box::new(InstanceOf { unit: crate::units::UnitKey([0, 0]), name: String::new(), row: None })),
        selector: None,
        text_selector: None,
        choices: Vec::new(),
        choice_set: None,
        deferred: None,
        part: false,
    };
    let block = SlotBlock {
        instrs: 0..proto.instrs.len(),
        props: r.props_at..r.props_at + proto.props.len(),
        behaviors: 0..proto.behaviors.len(),
        zones: 0..proto.zones.len(),
        rules: 0..proto.rules.len(),
        zblocks: 0..proto.zblocks.len(),
        zone_springs: 0..proto.zone_springs.len(),
        facts: r.facts_at..r.facts_at + proto.facts.len(),
        zparent_base: proto.src_zparent,
        copies_base: proto.src_copies,
    };
    let mut reloc = ProtoReloc::new(proto, &slot, &block);
    reloc.shaders = sorted(&r.shaders);
    let aliases: Vec<(&'static str, PropId)> = proto.prop_aliases.iter().map(|&(n, p)| (n, reloc.prop(p))).collect();
    let s = reloc.stamp();
    let mut out = proto.clone();
    out.instrs = s.instrs;
    out.props = s.props;
    out.behaviors = s.behaviors;
    out.zones = s.zones;
    out.rules = s.rules;
    out.zblocks = s.zblocks;
    out.zone_springs = s.zone_springs;
    out.facts = s.facts;
    out.springs = s.springs;
    out.prop_aliases = aliases;
    out.src_props = r.props_at;
    out.src_facts = r.facts_at;
    out
}

/// A site of `proto` (`UnitProto::nested`) with its ids renumbered by `r`, as `renumbered` does the
/// proto: what it reads and what its maps give, in the numbers the renumbered proto has.
pub fn renumbered_site(proto: &LazyProto, r: &Renumber, site: &LazySlot) -> LazySlot {
    let proto = proto.whole.as_deref().unwrap_or(proto);
    let sorted = |v: &[(u32, u32)]| {
        let mut v = v.to_vec();
        v.sort_unstable();
        v
    };
    let mut slot = proto_slot(proto, r);
    slot.row_signals = sorted(&r.signals);
    slot.when = Expr::K(1.0);
    let block = SlotBlock {
        instrs: 0..proto.instrs.len(),
        props: r.props_at..r.props_at + proto.props.len(),
        behaviors: 0..proto.behaviors.len(),
        zones: 0..proto.zones.len(),
        rules: 0..proto.rules.len(),
        zblocks: 0..proto.zblocks.len(),
        zone_springs: 0..proto.zone_springs.len(),
        facts: r.facts_at..r.facts_at + proto.facts.len(),
        zparent_base: proto.src_zparent,
        copies_base: proto.src_copies,
    };
    let mut reloc = ProtoReloc::new(proto, &slot, &block);
    let mut out = reloc.unit_site(site);
    // (Renumbered, not placed: it keeps its own name and no instance's `when`.)
    out.when = reloc.expr(&site.when);
    if let Some(i) = &mut out.instance {
        i.name = site.instance.as_ref().map_or_else(String::new, |x| x.name.clone());
    }
    for (c, was) in out.choices.iter_mut().zip(&site.choices) {
        c.name = was.name.clone();
    }
    out
}

/// The slot `renumbered` relocates a proto through: an instance of no site whose maps are `r`'s.
fn proto_slot(proto: &LazyProto, r: &Renumber) -> LazySlot {
    let sorted = |v: &[(u32, u32)]| {
        let mut v = v.to_vec();
        v.sort_unstable();
        v
    };
    LazySlot {
        row: false, present: None, row_scroll: None, row_at: None, row_in_view: None, row_seen: None,
        proto: 0,
        row_k: proto.row_k,
        when: Expr::K(1.0),
        at_instr: 0,
        at_behavior: 0,
        at_rule: 0,
        size_w: r.size_w.map(PropId).unwrap_or(SIZE_W_PLACEHOLDER),
        size_h: r.size_h.map(PropId).unwrap_or(SIZE_H_PLACEHOLDER),
        under: Vec::new(),
        visible: None,
        within: None,
        zblock: None,
        row_facts: sorted(&r.facts),
        row_texts: sorted(&r.texts),
        row_props: sorted(&r.props),
        row_images: sorted(&r.images),
        row_signals: sorted(&r.signals),
        instance: Some(Box::new(InstanceOf { unit: crate::units::UnitKey([0, 0]), name: String::new(), row: None })),
        selector: None,
        text_selector: None,
        choices: Vec::new(),
        choice_set: None,
        deferred: None,
        part: false,
    }
}

/// The signals and shaders a proto names: its rules' (`on`, `emit`), its particles' `burst`, its
/// shaders' (`shader`, a group's `effects` shader). Sorted, once each.
pub fn signals_and_shaders(proto: &LazyProto) -> (Vec<u32>, Vec<u32>) {
    let (mut signals, mut shaders) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
    for r in &proto.rules {
        if let Trigger::On(s) = &r.when {
            signals.insert(s.0);
        }
        for e in &r.effects {
            if let Effect::Signal(s, _) | Effect::SignalWith(s, _) = e {
                signals.insert(s.0);
            }
        }
    }
    for i in &proto.instrs {
        match i {
            Instr::Particles(p) => {
                if let Some(s) = p.burst {
                    signals.insert(s.0);
                }
            }
            Instr::Shader(s) => {
                shaders.insert(s.shader);
            }
            Instr::Effect(x) => {
                if let Some(s) = &x.shader {
                    shaders.insert(s.shader);
                }
            }
            _ => {}
        }
    }
    (signals.into_iter().collect(), shaders.into_iter().collect())
}

/// What a closed proto (a unit's, after `renumbered`) names outside itself without a name for it:
/// every property, fact, text, image, signal and shader it uses has to be its own (local, or one of
/// the `own_*` the unit carries: the first `own_texts` texts, …) or in its `ext_*` (`ext_signals`
/// for signals, by their number); every zone, instruction and `z:` block it points at, its own; a
/// `z:` parent, its own or the root (0). Each that is not, said (empty: closed).
pub fn leaks(proto: &LazyProto, own_texts: usize, own_images: usize, signals: &[u32], own_shaders: usize) -> Vec<String> {
    let mut ids = IdCollector::default();
    for i in &proto.instrs {
        ids.instr(i);
    }
    for b in &proto.behaviors {
        ids.behavior(b);
    }
    for z in &proto.zones {
        ids.zone(z);
    }
    for r in &proto.rules {
        ids.rule(r);
    }
    for zb in &proto.zblocks {
        ids.expr(&zb.z);
    }
    for &(_, h, p) in &proto.zone_springs {
        ids.props.insert(h.0);
        ids.props.insert(p.0);
    }
    for &(p, _) in &proto.springs {
        ids.props.insert(p.0);
    }
    for &(_, p) in &proto.prop_aliases {
        ids.props.insert(p.0);
    }
    let mut out = Vec::new();
    let sorted = |set: &HashSet<u32>| {
        let mut v: Vec<u32> = set.iter().copied().collect();
        v.sort_unstable();
        v
    };
    let local_props = proto.src_props as u32..(proto.src_props + proto.props.len()) as u32;
    for p in sorted(&ids.props) {
        if !local_props.contains(&p) && PropId(p) != SIZE_W_PLACEHOLDER && PropId(p) != SIZE_H_PLACEHOLDER && !proto.ext_props.iter().any(|(q, _)| q.0 == p) {
            out.push(format!("property {p}"));
        }
    }
    let local_facts = proto.src_facts as u32..(proto.src_facts + proto.facts.len()) as u32;
    for f in sorted(&ids.facts) {
        if !local_facts.contains(&f) && !proto.ext_facts.iter().any(|(q, _)| q.0 == f) {
            out.push(format!("fact {f}"));
        }
    }
    for t in sorted(&ids.texts) {
        if t as usize >= own_texts && !proto.ext_texts.iter().any(|(q, _)| q.0 == t) {
            out.push(format!("text {t}"));
        }
    }
    for i in sorted(&ids.images) {
        if i as usize >= own_images && !proto.ext_images.iter().any(|(q, _)| q.0 == i) {
            out.push(format!("image {i}"));
        }
    }
    let (sigs, shaders) = signals_and_shaders(proto);
    for s in sigs {
        if !signals.contains(&s) {
            out.push(format!("signal {s}"));
        }
    }
    for s in shaders {
        if s as usize >= own_shaders {
            out.push(format!("shader {s}"));
        }
    }
    let zones = proto.zones.len() as u32;
    let zone_ids = |t: &Trigger| -> Vec<u32> {
        use Trigger::*;
        match t {
            Enter(z) | Leave(z) | Press(z) | Double(z) | Grab(z) | PressWith(z, _) | Release(z) | Wheel(z) | Pinch(z) | Drag(z) | Throw(z) | Receive(z) | Carry(z) => vec![z.0],
            Hold { zone, .. } => vec![zone.0],
            Above { zone, also, .. } | Away { zone, also, .. } => std::iter::once(zone.0).chain(also.iter().map(|z| z.0)).collect(),
            _ => Vec::new(),
        }
    };
    for r in &proto.rules {
        let mut zs = zone_ids(&r.when);
        zs.extend(r.effects.iter().filter_map(|e| if let Effect::Ripple(z) = e { Some(z.0) } else { None }));
        for z in zs.into_iter().filter(|&z| z >= zones) {
            out.push(format!("zone {z} (of a rule)"));
        }
    }
    for (k, z) in proto.zones.iter().enumerate() {
        if z.at > proto.instrs.len() {
            out.push(format!("instruction {} (of zone {k})", z.at));
        }
        if let Some(w) = z.within.filter(|w| w.0 >= zones) {
            out.push(format!("zone {} (the list zone {k} is in)", w.0));
        }
        if let Some(b) = z.zblock.filter(|&b| b as usize >= proto.zblocks.len()) {
            out.push(format!("z: block {b} (of zone {k})"));
        }
    }
    for &(z, _, _) in &proto.zone_springs {
        if z.0 >= zones {
            out.push(format!("zone {} (of a hover spring)", z.0));
        }
    }
    for zb in &proto.zblocks {
        if zb.range.end > proto.instrs.len() {
            out.push(format!("instructions {:?} (of a z: block)", zb.range));
        }
        if zb.parent != 0 && zb.parent < proto.src_zparent {
            out.push(format!("z: parent {} (outside it, not the root)", zb.parent));
        }
    }
    out.dedup();
    out
}

// ── Static ID collector (used once at compile time to build `ext_*` tables) ──

#[derive(Default)]
pub struct IdCollector {
    pub props: HashSet<u32>,
    pub facts: HashSet<u32>,
    pub texts: HashSet<u32>,
    pub images: HashSet<u32>,
}

impl IdCollector {
    pub fn expr(&mut self, e: &Expr) {
        let (mut ps, mut fs) = (Vec::new(), Vec::new());
        e.inputs(&mut ps, &mut fs);
        self.props.extend(ps);
        self.facts.extend(fs);
    }
    pub fn kid(&mut self, k: &Kid) {
        match k.get() {
            KidRef::Leaf(e) => self.expr(&e),
            KidRef::Tree(e) => self.expr(e),
        }
    }
    fn opt_box(&mut self, e: &Option<Box<Expr>>) {
        if let Some(e) = e {
            self.expr(e);
        }
    }
    pub fn opt(&mut self, e: &Option<Expr>) {
        if let Some(e) = e {
            self.expr(e);
        }
    }
    pub fn opt_kid(&mut self, k: &Option<Kid>) {
        if let Some(k) = k {
            self.kid(k);
        }
    }
    pub fn point(&mut self, p: &Point) {
        self.expr(&p.0);
        self.expr(&p.1);
    }
    pub fn kid_point(&mut self, p: &KidPoint) {
        self.kid(&p.0);
        self.kid(&p.1);
    }
    pub fn color(&mut self, c: &Color) {
        for x in c {
            self.kid(x);
        }
    }
    pub fn opt_color(&mut self, c: &Option<Color>) {
        if let Some(c) = c {
            self.color(c);
        }
    }
    pub fn shape(&mut self, s: &Shape) {
        match s {
            Shape::Ellipse { center, radius, scale } => {
                self.kid_point(center);
                self.kid(radius);
                self.kid_point(scale);
            }
            Shape::Rect { center, half_size, radius } => {
                self.kid_point(center);
                self.kid_point(half_size);
                self.kid(radius);
            }
            Shape::Arc { center, radius, opening, thickness } => {
                self.kid_point(center);
                self.kid(radius);
                self.kid(opening);
                self.kid(thickness);
            }
            Shape::Segment { from, to, thickness } => {
                self.kid_point(from);
                self.kid_point(to);
                self.kid(thickness);
            }
            Shape::Rotated(s, a) | Shape::Stroke(s, a) | Shape::Stepped(s, a) => {
                self.shape(s);
                self.kid(a);
            }
            Shape::Path { origin, steps, .. } => {
                self.kid_point(origin);
                for st in steps {
                    self.step(st);
                }
            }
        }
    }
    fn step(&mut self, s: &PathStep) {
        match s {
            PathStep::Line(p) => self.point(p),
            PathStep::Curve { via, to } => {
                self.point(via);
                self.point(to);
            }
            PathStep::Only { when, step } => {
                self.expr(when);
                self.step(step);
            }
        }
    }
    pub fn transform(&mut self, t: &Transform) {
        self.kid_point(&t.pivot);
        self.kid(&t.rotate);
        self.kid_point(&t.scale);
        self.kid_point(&t.translate);
    }
    fn shadow(&mut self, s: &Shadow) {
        self.point(&s.offset);
        self.expr(&s.blur);
        self.expr(&s.alpha);
        self.opt_color(&s.color);
    }
    fn glass(&mut self, g: &Glass) {
        for e in [&g.amount, &g.lens, &g.refraction, &g.dispersion, &g.dome, &g.ripple, &g.frost, &g.smoke, &g.milk, &g.tint, &g.vivid, &g.mirror, &g.highlight] {
            self.expr(e);
        }
        if let Some((a, b)) = &g.shine {
            self.expr(a);
            self.expr(b);
        }
    }
    fn paint(&mut self, p: &Paint) {
        match p {
            Paint::Color(c) => self.color(c),
            Paint::Gradient { from, to, stops, .. } => {
                self.point(from);
                self.point(to);
                for (e, c) in stops {
                    self.expr(e);
                    self.color(c);
                }
            }
        }
    }
    pub(crate) fn content(&mut self, c: &Content) {
        match c {
            Content::Literal(_) => {}
            Content::Number(e, _, _) => self.expr(e),
            Content::Live(t) => {
                self.texts.insert(t.0);
            }
            Content::Template(ps) => self.pieces(ps),
            Content::Translated { locale, versions } => {
                self.facts.insert(locale.0);
                for v in versions {
                    self.content(v);
                }
            }
            Content::Pick(e, vs) => {
                self.expr(e);
                for v in vs {
                    self.content(v);
                }
            }
        }
    }
    fn pieces(&mut self, ps: &[Piece]) {
        for x in ps {
            match x {
                Piece::Literal(_) | Piece::Empty => {}
                Piece::Live(t, _) => {
                    self.texts.insert(t.0);
                }
                Piece::Number(e, _) | Piece::TimeSpan(e) | Piece::Name(e, _) => self.expr(e),
                Piece::Optional(i) | Piece::Span(i) => self.pieces(i),
                Piece::Same(a, b) => {
                    self.pieces(a);
                    self.pieces(b);
                }
                Piece::Pick(e, ids, _) => {
                    self.expr(e);
                    for t in ids {
                        self.texts.insert(t.0);
                    }
                }
            }
        }
    }
    fn style(&mut self, s: &Style) {
        self.color(&s.color);
        self.opt(&s.size);
        self.opt(&s.weight_of);
        self.opt(&s.lines_of);
        if let Some(t) = s.family_from {
            self.texts.insert(t.0);
        }
        for m in &s.marks {
            self.expr(&m.from);
            self.expr(&m.to);
            self.opt_color(&m.color);
        }
        if let Some(mc) = &s.markdown_colors {
            for c in mc.iter() {
                self.opt_color(c);
            }
        }
        if let Some(cb) = &s.code_block {
            self.color(cb);
        }
    }
    pub fn instr(&mut self, i: &Instr) {
        match i {
            Instr::Group { shadow } => {
                if let Some(s) = shadow {
                    self.shadow(s);
                }
            }
            Instr::Shape { shape, fusion, show } => {
                self.shape(shape);
                self.expr(fusion);
                if let Some(s) = show {
                    self.expr(s);
                }
            }
            Instr::Fill { paint, alpha, rim, light, border, glass_spec } => {
                self.paint(paint);
                self.kid(alpha);
                self.kid(rim);
                if let Some(l) = light {
                    self.expr(&l.from_y);
                }
                if let Some(b) = border {
                    self.expr(&b.0);
                    self.color(&b.1);
                    self.expr(&b.2);
                }
                if let Some(g) = glass_spec {
                    self.glass(g);
                }
            }
            Instr::Clip(c) => {
                if let Some(c) = c {
                    self.shape(&c.0);
                }
            }
            Instr::Transform(t) => {
                if let Some(t) = t {
                    self.transform(t);
                }
            }
            Instr::Opacity(o) => self.opt(o),
            Instr::Particles(p) => {
                self.point(&p.at);
                self.point(&p.area);
                self.expr(&p.life.0);
                self.expr(&p.life.1);
                self.expr(&p.speed.0);
                self.expr(&p.speed.1);
                self.expr(&p.direction);
                self.expr(&p.spread);
                self.point(&p.gravity);
                self.expr(&p.drag);
                self.expr(&p.size.0);
                self.expr(&p.size.1);
                self.color(&p.colors.0);
                self.color(&p.colors.1);
                self.expr(&p.opacity.0);
                self.expr(&p.opacity.1);
                self.expr(&p.emit);
                self.expr(&p.alpha);
            }
            Instr::TextFx(f) => {
                if let Some(g) = &f.gradient {
                    self.paint(g);
                }
                if let Some((e, c)) = &f.outline {
                    self.expr(e);
                    self.color(c);
                }
                if let Some(s) = &f.shadow {
                    self.shadow(s);
                }
                if let Some(p) = &f.letter_move {
                    self.point(p);
                }
                self.opt(&f.letter_opacity);
                self.opt(&f.letter_scale);
            }
            Instr::Selectable(c) => self.color(c),
            Instr::Effect(x) => {
                self.expr(&x.alpha);
                self.opt(&x.blur);
                if let Some((a, b, c)) = &x.glow {
                    self.expr(a);
                    self.expr(b);
                    self.opt_color(c);
                }
                self.opt(&x.saturation);
                self.opt(&x.brightness);
                self.opt(&x.contrast);
                self.opt(&x.hue);
                if let Some(m) = &x.mask {
                    match m {
                        Mask::Linear(a, b) => {
                            self.point(a);
                            self.point(b);
                        }
                        Mask::Radial(a, b, c) => {
                            self.point(a);
                            self.expr(b);
                            self.expr(c);
                        }
                    }
                }
                if let Some(s) = &x.shader {
                    for e in &s.values {
                        self.expr(e);
                    }
                    self.opt(&s.time);
                    self.opt(&s.on);
                }
                if let Some(p) = &x.pixel {
                    self.expr(&p.cell);
                    self.point(&p.size);
                    self.opt_color(&p.outline);
                    self.opt(&p.levels);
                }
            }
            Instr::Fade(e) => self.expr(e),
            Instr::Solid { shape, color, alpha, glass_spec } => {
                self.shape(shape);
                self.color(color);
                self.kid(alpha);
                if let Some(g) = glass_spec {
                    self.glass(g);
                }
            }
            Instr::Shader(s) => {
                self.expr(&s.target.0);
                self.expr(&s.target.1);
                self.expr(&s.target.2);
                self.expr(&s.target.3);
                self.expr(&s.corner);
                self.expr(&s.steps);
                self.expr(&s.alpha);
                for e in &s.values {
                    self.expr(e);
                }
                for c in &s.colors {
                    self.color(c);
                }
                self.opt(&s.time);
                if let Some(p) = &s.pointer {
                    self.point(p);
                }
            }
            Instr::Text { content, at, width, style, alpha, measure, .. } => {
                self.content(content);
                self.point(at);
                self.opt_kid(width);
                self.style(style);
                self.kid(alpha);
                if let Some((a, b)) = measure {
                    self.props.insert(a.0);
                    self.props.insert(b.0);
                }
            }
            Instr::Field(f) => {
                self.texts.insert(f.text.0);
                self.point(&f.at);
                self.expr(&f.width);
                self.style(&f.style);
                self.expr(&f.alpha);
                self.content(&f.placeholder);
                self.color(&f.selection);
                self.opt(&f.height);
                self.expr(&f.send);
                if let Some(m) = &f.mentions {
                    self.color(&m.0);
                    self.opt_color(&m.1);
                }
                if let Some(k) = &f.caret {
                    self.opt_color(&k.color);
                }
            }
            Instr::Image { image, target, alpha, tint, cell, .. } => {
                self.images.insert(image.0);
                self.expr(&target.0);
                self.expr(&target.1);
                self.expr(&target.2);
                self.expr(&target.3);
                self.expr(alpha);
                if let Some(c) = tint {
                    self.color(c);
                }
                if let Some(c) = cell {
                    self.expr(&c.0);
                    self.expr(&c.1);
                    self.expr(&c.2);
                }
            }
            Instr::Html(h) => {
                self.images.insert(h.image.0);
                self.expr(&h.target.0);
                self.expr(&h.target.1);
                self.expr(&h.target.2);
                self.expr(&h.target.3);
                self.expr(&h.alpha);
                if let Some((a, b, c)) = h.measure {
                    self.props.insert(a.0);
                    self.props.insert(b.0);
                    self.props.insert(c.0);
                }
                if let Some(c) = &h.style {
                    self.content(c);
                }
            }
            Instr::Window { .. } | Instr::Terminal(_) => {}
        }
    }
    pub fn behavior(&mut self, b: &Behavior) {
        match b {
            Behavior::Blink { prop, .. } => {
                self.props.insert(prop.0);
            }
            Behavior::Wave { prop, amplitude, .. } => {
                self.props.insert(prop.0);
                self.expr(amplitude);
            }
            Behavior::Follow { prop, to } | Behavior::Bind { prop, to } => {
                self.props.insert(prop.0);
                self.expr(to);
            }
            Behavior::Sort { keys, ord, pos } => {
                for e in keys.iter().flatten() {
                    self.expr(e);
                }
                for p in ord.iter().chain(pos) {
                    self.props.insert(p.0);
                }
            }
            Behavior::Places { places, lengths, start, at } => {
                for e in places.iter().chain(lengths).chain([&**start]) {
                    self.expr(e);
                }
                for p in at {
                    self.props.insert(p.0);
                }
            }
            Behavior::Keep { scroll, starts, lengths, until, pinned } => {
                self.props.insert(scroll.0);
                for e in starts.iter().chain(lengths).chain([&**until]) {
                    self.expr(e);
                }
                if let Some(f) = pinned {
                    self.facts.insert(f.0);
                }
            }
            Behavior::Stick { scroll, until, pinned, shown } => {
                self.props.insert(scroll.0);
                self.expr(until);
                self.facts.insert(pinned.0);
                self.expr(shown);
            }
            Behavior::Advance { prop, per_second } => {
                self.props.insert(prop.0);
                self.expr(per_second);
            }
            Behavior::Gaze { x, y, center, rest, .. } => {
                self.props.insert(x.0);
                self.props.insert(y.0);
                self.point(center);
                self.point(rest);
            }
        }
    }
    pub fn zone(&mut self, z: &Zone) {
        self.shape(&z.shape);
        self.expr(&z.active);
        self.opt(&z.cursor_when);
        for t in z.under.iter() {
            self.transform(t);
        }
        if let Some(c) = &z.carries {
            self.content(c);
        }
        if let Some(c) = &z.carry_icon {
            self.content(c);
        }
        if let Some(c) = &z.label {
            self.content(c);
        }
        if let Some(p) = z.scrolls {
            self.props.insert(p.0);
        }
        if let Some(t) = &z.told {
            if let Some(v) = &t.value {
                match v {
                    Said::Text(c) => self.content(c),
                    Said::Number(e) => self.expr(e),
                }
            }
            self.opt(&t.checked);
            self.opt(&t.selected);
        }
        if let Some(h) = &z.handle {
            self.expr(&h.window);
        }
        self.opt(&z.yields);
    }
    pub fn rule(&mut self, r: &Rule) {
        match &r.when {
            Trigger::Submit(t) => {
                self.texts.insert(t.0);
            }
            Trigger::Idle { during, .. } | Trigger::Every { during, .. } | Trigger::Change(during) => self.expr(during),
            Trigger::Still { value, .. } => self.expr(value),
            _ => {}
        }
        self.opt(&r.guard);
        for e in &r.effects {
            match e {
                Effect::Animate(t) => {
                    self.props.insert(t.prop.0);
                    self.expr(&t.to);
                }
                Effect::Fact(f, v) => {
                    self.facts.insert(f.0);
                    self.expr(v);
                }
                Effect::FactAt(fs, i, v) => {
                    for f in fs {
                        self.facts.insert(f.0);
                    }
                    self.expr(i);
                    self.expr(v);
                }
                Effect::Toggle(f) => {
                    self.facts.insert(f.0);
                }
                Effect::Signal(_, v) => self.opt(v),
                Effect::SignalWith(_, vs) => {
                    for (_, v) in vs {
                        self.expr(v);
                    }
                }
                Effect::Impulse(p, v) => {
                    self.props.insert(p.0);
                    self.expr(v);
                }
                Effect::Fling { prop, until, pinned, .. } | Effect::Halt { prop, until, pinned } => {
                    self.props.insert(prop.0);
                    self.expr(until);
                    if let Some(f) = pinned {
                        self.facts.insert(f.0);
                    }
                }
                Effect::FocusField(Some(t)) => {
                    self.texts.insert(t.0);
                }
                Effect::Text(t, v) => {
                    self.texts.insert(t.0);
                    if let TextValue::Of(o) = v {
                        self.texts.insert(o.0);
                    }
                }
                Effect::Window(_, v) | Effect::Accept(v) | Effect::WindowAside(v) => self.expr(v),
                Effect::Launch(c) => self.content(c),
                Effect::Dock(a, b, _) | Effect::Workspace(a, b) => {
                    self.expr(a);
                    self.opt_box(b);
                }
                Effect::WindowTo(a, b) | Effect::WindowSwap(a, b) => {
                    self.expr(a);
                    self.expr(b);
                }
                Effect::WindowToWorkspace(a, b, c) => {
                    self.expr(a);
                    self.expr(b);
                    self.opt_box(c);
                }
                Effect::WorkspaceClose(a, c) => {
                    self.expr(a);
                    self.opt_box(c);
                }
                Effect::WorkspaceTo(a, b, c) => {
                    self.expr(a);
                    self.opt_box(b);
                    self.expr(c);
                }
                Effect::Pick(Some((_, v))) => self.expr(v),
                _ => {}
            }
        }
    }
}

// ── Runtime state (owned by the render thread) ───────────────────

#[derive(Default)]
pub struct SlotState {
    pub parent: Option<usize>,
    /// The mount sites written in it, in their order.
    pub children: Vec<usize>,
    /// What its prototype hides, in its order: when each is to be there, and its slot while it is.
    pub parts: Vec<PartAt>,
    pub block: Option<SlotBlock>,
    /// The proto the block (when attached) was stamped from: a value mount's candidate is picked
    /// per instance and can change, so it is not always `LazySlot::proto` (`docs/design-units.md` 8).
    pub proto: Option<u32>,
    pub choice: Option<usize>,
    pub hidden_since: Option<Instant>,
    /// The scene's `time` and what its behaviors make from it; and whether a zone, a rule or a behavior
    /// of its own that is no plain sum goes with them.
    pub clock: Vec<u32>,
    pub by_clock: bool,
    /// Far away, when it was last looked at whether it moves by itself (`LazyRuntime::moves`), and if so.
    pub moves: Option<(Instant, bool)>,
    pub attached_at: Option<Instant>,
    /// Facts and properties whose `Readers` lists we appended this slot's behaviors to (for O(part) detach).
    pub reader_facts: Vec<u32>,
    pub reader_props: Vec<u32>,
    /// Edges added to `Onlookers::extra_feeds` for this slot (for O(part) detach).
    pub onlooker_edges: Vec<(u32, u32)>,
    /// A row instance (§14): whether its size was measured, and the values of its record's facts then
    /// (measured again when they change while it is detached).
    pub measured: Option<u64>,
    /// What its record said (as `measured`) when its texts were asked for ahead of its measuring.
    pub asked: Option<u64>,
    /// It has a height to be placed with, measured or (while `measured` is none) a guess.
    pub sized: bool,
    /// Among its row's mount sites, which one it is (the row prototype's order), for the size a
    /// row measured per site and candidate.
    pub site: u32,
    pub text_sizes: Vec<(usize, f32)>,
    /// A row's sites, by their order and the prototype shown there: the size each had the last time
    /// it was attached, so a row seen once keeps exactly its height while it is far.
    pub site_sizes: Vec<(u32, u32, [f32; 2])>,
    /// What a row instance had of its own when it was let go: the facts a rule changed and the
    /// properties a rule or a spin left away from where they started, by their place in the
    /// prototype. Given back when the row comes back (§14 B, `docs/design-deferred-include.md`).
    pub kept: Option<Box<Kept>>,
    /// The zone ids its last block had, and those of what it hides that was attached, by their place
    /// in its whole prototype: what an order naming one of them is answered from while the row is
    /// away (`--say`, a screen reader).
    pub zones: Vec<(&'static str, u32)>,
    /// The same for the sites attached inside it, by their order among them and their prototype.
    pub child_zones: Vec<(u32, u32, Vec<(&'static str, u32)>)>,
    /// Until when it is kept attached: while an order that named something in it is being carried
    /// out (the scroll to it, the press), so the block it named is not let go mid-way.
    pub held_until: Option<Instant>,
}

/// Something a prototype hides, at one of its instances (`LazyRuntime::ask_parts`).
pub struct PartAt {
    pub when: Expr,
    pub slot: Option<usize>,
    /// It has come in since its instance did.
    pub came: bool,
}

/// A part's place among what its instance keeps (`Kept::order`): after every site's.
const PART: u32 = 1 << 31;

/// A row's own state, kept while it is far: its facts and properties by their place in the
/// prototype's own lists (a detached row's block may be reused by another row, so names would
/// not do; the prototype does not change under it). What the sites attached inside it had is
/// kept too (`children`), by their order and prototype: a piece far away is let go whole, its
/// state given back when it returns.
#[derive(Default, Clone, Debug)]
pub struct Kept {
    /// The prototype it was kept from: one that changed (a unit's new compile) is not given back.
    pub proto: u32,
    /// `(place in the prototype's props, x, v, target)` for those away from where they start.
    pub props: Vec<(u32, f32, f32, f32)>,
    /// `(place in the prototype's facts, value)` for those a rule changed.
    pub facts: Vec<(u32, f32)>,
    /// The sites attached inside it, as they were.
    pub children: Vec<Kept>,
    /// Its place among its parent's sites (only a child's entry uses it).
    pub order: u32,
}

/// A part that came in or went: its ranges, and the properties outside it that what came in reads.
pub struct Change {
    pub block: SlotBlock,
    pub reads: Vec<u32>,
}

/// The parts that came in and went, in order. Who keeps something worked out for the whole scene
/// (the rules by when they fire, the behaviors awake, who sleeps…) remembers up to which of these it
/// has seen, and looks again only at those that came after: a row costs that row.
pub struct Changes {
    /// The number of the first one kept. (From 1: whoever has seen none looks at everything.)
    from: u64,
    kept: std::collections::VecDeque<Change>,
}

/// Which of a prototype's properties are worked out from others by its `Bind`s alone, with nothing of
/// theirs read again (two that read each other remember): those need no keeping.
fn worked_out(p: &LazyProto) -> Vec<bool> {
    let local = |q: PropId| {
        let k = (q.0 as usize).checked_sub(p.src_props)?;
        match &p.own {
            Some(own) => own.prop(k),
            None => (k < p.props.len()).then_some(k),
        }
    };
    let mut binds: Vec<(usize, Vec<usize>)> = Vec::new();
    for b in &p.behaviors {
        if let Behavior::Bind { prop, to } = b
            && let Some(k) = local(*prop)
        {
            let (mut props, mut facts) = (Vec::new(), Vec::new());
            to.inputs(&mut props, &mut facts);
            binds.push((k, props.iter().filter_map(|q| local(PropId(*q))).collect()));
        }
    }
    let mut waits = vec![0u32; p.props.len()];
    for (k, _) in &binds {
        waits[*k] += 1;
    }
    let mut made = vec![false; p.props.len()];
    loop {
        let before = binds.len();
        binds.retain(|(k, reads)| {
            let known = reads.iter().all(|q| waits[*q] == 0);
            if known {
                waits[*k] -= 1;
                made[*k] = waits[*k] == 0;
            }
            !known
        });
        if binds.len() == before {
            return made;
        }
    }
}

/// How many are kept: whoever is further behind looks at everything.
const CHANGES_KEPT: usize = 1024;

impl Default for Changes {
    fn default() -> Self {
        Changes { from: 1, kept: Default::default() }
    }
}

impl Changes {
    pub fn note(&mut self, block: SlotBlock, reads: Vec<u32>) {
        if self.kept.len() == CHANGES_KEPT {
            self.kept.pop_front();
            self.from += 1;
        }
        self.kept.push_back(Change { block, reads });
    }

    /// Another scene: everyone looks at all of it.
    fn all_anew(&mut self) {
        self.from += self.kept.len() as u64 + 1;
        self.kept.clear();
    }

    /// Those that came after `seen`, which is brought up to now; `None`: everything is to be looked
    /// at. What a range holds is asked of the scene (a part may have gone again, or another be there).
    pub fn since(&self, seen: &mut u64) -> Option<std::collections::vec_deque::Iter<'_, Change>> {
        let now = self.from + self.kept.len() as u64;
        let was = std::mem::replace(seen, now);
        (self.from..=now).contains(&was).then(|| self.kept.range((was - self.from) as usize..))
    }
}

#[derive(Default)]
pub struct LazyRuntime {
    pub changes: Changes,
    pub slots: Vec<SlotState>,
    free_sites: Vec<usize>,
    /// Per-prototype free list of identically sized `SlotBlock`s (no compaction needed).
    pub free_lists: Vec<Vec<SlotBlock>>,
    pub next_zparent: u32,
    pub next_copies: usize,
    /// Ranges currently sitting in `free_lists` (detached holes): excluded from zones, behaviors, rules.
    pub detached_instrs: Vec<Range<usize>>,
    pub detached_behaviors: Vec<Range<usize>>,
    pub detached_rules: Vec<Range<usize>>,
    /// Spliced behavior order (`Some` whenever any lazy branch has ever been attached).
    pub behavior_order: Option<Vec<u32>>,
    /// Spliced rule order (`Some` whenever any lazy branch has ever been attached).
    pub rule_order: Option<Vec<u32>>,
    /// Increments on every attach or detach so `z_memo` / `compose_memo` / `awake` refresh.
    pub generation: u64,
    /// The one of the last look at the rows out of sight (`row_size::measure`).
    pub(crate) rows_calm: u64,
    pub total_attaches: usize,
    pub total_reuses: usize,
    pub total_detaches: usize,
    pub total_measures: usize,
    /// The row lists whose first frame was measured: until then no row has a place yet.
    pub placed_lists: std::collections::HashSet<u32>,
    pub measure_scale: Option<u32>,
    /// Every row that is there had its size when they were last looked at: while this is the same
    /// —attached and let go, the texts written, the scale— and nothing in `rows_read` is written, it
    /// has it still (`row_size::measure`).
    pub(crate) rows_sized: Option<(u64, u64, u32)>,
    /// What the rows' sizes and whether they are there read: a bit for each property, and each fact.
    pub(crate) rows_read: Option<(Vec<u64>, Vec<u64>)>,
    pub(crate) rows_written: Vec<u32>,
    /// The scrolls of the lists that hold what is seen where it is (`keep:`), and of those that
    /// follow their end (`stick:`) with the fact that says they do now.
    pub keep_scrolls: std::collections::HashSet<u32>,
    pub stick_scrolls: HashMap<u32, crate::scene::FactId>,
    /// The last size a prototype's instance measured, by proto: a row far from the view whose
    /// piece is not attached is measured with the one last known (§14).
    pub last_sizes: HashMap<u32, [f32; 2]>,
    /// Whether the lists with rows as instances were placed once, after the first rows were measured (§14).
    pub(crate) plans: HashMap<u32, crate::render::row_size::Plan>,
    pub(crate) scratch: crate::render::row_size::Scratch,
    pub(crate) ahead: crate::render::Ahead,
    /// The texts of each prototype and the groups that may hide them (`render::TextStep`).
    pub(crate) proto_texts: HashMap<u32, Vec<crate::render::TextStep>>,
    /// Rows attached whose texts were asked for and have not all come, with those: the round one
    /// of them is seen waits for what it lacks.
    pub(crate) unshaped: Vec<(usize, Vec<crate::text::LayoutKey>)>,
    /// What an instance of each prototype reads (`Reads`), the first time one is stamped.
    pub reads_of: HashMap<u32, std::sync::Arc<Reads>>,
    /// Added by track H: slots of a unit swapped for a new compile of it (`crate::units::reload::swap_in`),
    /// with the proto their block (if attached) is of: detached on the next pass whatever their
    /// grace, and attached again from their new proto in the same pass.
    pub swap_now: Vec<(usize, usize)>,
    /// What an instance swapped had, by name, for the one attached in its place to start from:
    /// its properties (`x`, `v`, `target`) and its own facts.
    /// Held while it is there: what it hides takes its own from it when it comes in.
    pub carry: HashMap<usize, Arc<Carried>>,
    /// The properties every slot's condition reads, in order, worked out again when the slots change;
    /// and those of the ones that never come nor go (the sites are, with their rows).
    reads: Option<Vec<u32>>,
    reads_fixed: Option<Vec<u32>>,
    /// Which slots the next look has to go through; `None`: all of them, and worked out again.
    to_look: Option<ToLook>,
    /// The attached instances that hide something (`SlotState::parts`), and what the conditions of
    /// what they hide read, a bit for each property and fact: while nothing of it is written none has
    /// to be asked.
    with_parts: Vec<usize>,
    /// Rows far away that are to go before their time (`rows_kept`).
    pub(crate) too_many: HashSet<usize>,
    parts_read: (Vec<u64>, Vec<u64>),
    /// Parts given a slot whose block is still to be stamped, in order.
    asked: Vec<usize>,
    /// For each prototype, its properties that are worked out from the rest (`worked_out`).
    worked_out: HashMap<u32, Arc<Vec<bool>>>,
    written: Vec<u32>,
}

/// The slots by what their conditions read, and those a round's first look has to go through: the
/// ones that read something written since, the ones that have just come, and the ones left waiting
/// (to be let go, for a unit still loading, for their turn). Looking at any other would find what
/// was found. A row that is not attached is in none of it, nor are its sites, which are made with
/// it: the look before the scroll does nothing with them, and they are most of the slots.
#[derive(Default)]
struct ToLook {
    by_prop: HashMap<u32, Vec<u32>, ByNumber>,
    by_fact: HashMap<u32, Vec<u32>, ByNumber>,
    /// Chosen by a text, which says nothing of who reads it: looked at always.
    by_text: std::collections::BTreeSet<u32>,
    /// What each one reads: the properties and the facts.
    of: HashMap<u32, (Vec<u32>, Vec<u32>), ByNumber>,
    pending: std::collections::BTreeSet<u32>,
    again: Vec<u32>,
}

type ByNumber = std::hash::BuildHasherDefault<crate::scene::KeyHasher>;

impl ToLook {
    fn come(&mut self, i: usize, slot: &LazySlot) {
        self.gone(i);
        let i = i as u32;
        let (mut props, mut facts) = (Vec::new(), Vec::new());
        slot.inputs(&mut props, &mut facts);
        for p in &props { self.by_prop.entry(*p).or_default().push(i); }
        for f in &facts { self.by_fact.entry(*f).or_default().push(i); }
        if slot.text_selector.is_some() { self.by_text.insert(i); }
        self.of.insert(i, (props, facts));
        self.pending.insert(i);
    }
    fn gone(&mut self, i: usize) {
        let i = i as u32;
        let Some((props, facts)) = self.of.remove(&i) else { return };
        for (reads, by) in [(props, &mut self.by_prop), (facts, &mut self.by_fact)] {
            for k in reads {
                if let Some(v) = by.get_mut(&k) {
                    v.retain(|x| *x != i);
                    if v.is_empty() { by.remove(&k); }
                }
            }
        }
        self.by_text.remove(&i);
        self.pending.remove(&i);
        self.again.retain(|x| *x != i);
    }
}

impl LazySlot {
    /// What its condition reads, and what picks its candidate if it is a mount chosen by a value.
    fn inputs(&self, props: &mut Vec<u32>, facts: &mut Vec<u32>) {
        self.when.inputs(props, facts);
        if let Some(s) = &self.selector {
            s.inputs(props, facts);
        }
    }
}

/// An instance's own state by name, carried across a swap (`LazyRuntime::carry`).
#[derive(Default, Debug)]
pub struct Carried {
    pub props: HashMap<&'static str, (f32, f32, f32)>,
    pub facts: HashMap<&'static str, f32>,
}

impl SlotState {
    pub fn keep_site_size(&mut self, site: u32, proto: u32, size: [f32; 2]) {
        self.site_sizes.retain(|s| (s.0, s.1) != (site, proto));
        self.site_sizes.push((site, proto, size));
    }
}

impl LazyRuntime {
    pub fn reset(&mut self, scene: &Scene) {
        self.free_sites.clear();
        self.slots = (0..scene.lazy.slots.len()).map(|_| SlotState::default()).collect();
        self.free_lists = (0..scene.lazy.protos.len()).map(|_| Vec::new()).collect();
        self.next_zparent = scene.lazy.next_zparent;
        self.next_copies = 1_000_000;
        self.changes.all_anew();
        self.detached_instrs.clear();
        self.detached_behaviors.clear();
        self.detached_rules.clear();
        self.behavior_order = None;
        self.rule_order = None;
        self.generation += 1;
        self.total_attaches = 0;
        self.total_reuses = 0;
        self.total_detaches = 0;
        self.last_sizes.clear();
        self.total_measures = 0;
        self.placed_lists.clear();
        self.keep_scrolls.clear();
        self.stick_scrolls.clear();
        self.measure_scale = None;
        self.rows_sized = None;
        self.rows_read = None;
        self.plans.clear();
        self.scratch = Default::default();
        self.ahead = Default::default();
        self.proto_texts.clear();
        self.unshaped.clear();
        self.reads_of.clear();
        self.swap_now.clear();
        self.carry.clear();
        self.recheck();
        self.with_parts.clear();
        self.too_many.clear();
        self.parts_read = Default::default();
        self.asked.clear();
        self.worked_out.clear();
    }

    fn look_list<'a>(to_look: &'a mut Option<ToLook>, slots: &[SlotState], scene: &Scene) -> &'a mut ToLook {
        to_look.get_or_insert_with(|| {
            let mut l = ToLook::default();
            for (i, slot) in scene.lazy.slots.iter().enumerate() {
                if !slot.row || slots.get(i).is_some_and(|s| s.block.is_some()) {
                    l.come(i, slot);
                }
            }
            l
        })
    }

    /// The properties the slots' conditions read.
    pub(crate) fn slot_props(&mut self, scene: &Scene) -> &[u32] {
        if self.reads.is_none() {
            let slots = &self.slots;
            let fixed = self.reads_fixed.get_or_insert_with(|| {
                let (mut props, mut facts) = (Vec::new(), Vec::new());
                for (i, s) in scene.lazy.slots.iter().enumerate() {
                    if slots.get(i).is_none_or(|s| s.parent.is_none()) {
                        s.inputs(&mut props, &mut facts);
                    }
                    // (`inputs` looks for each in the list: short lists, then.)
                    if props.len() > 256 {
                        props.sort_unstable();
                        props.dedup();
                    }
                    facts.clear();
                }
                props
            });
            let mut all = fixed.clone();
            all.extend(Self::look_list(&mut self.to_look, slots, scene).by_prop.keys());
            all.sort_unstable();
            all.dedup();
            self.reads = Some(all);
        }
        self.reads.as_deref().unwrap_or(&[])
    }

    /// A round's first look begins: what was written since the last one says who is looked at again.
    pub(crate) fn look_from(&mut self, scene: &Scene, props: &mut crate::render::Props, facts: &mut crate::render::Facts, forced: impl Iterator<Item = usize>) {
        let l = Self::look_list(&mut self.to_look, &self.slots, scene);
        props.take_written(crate::render::LOOK_SLOTS, &mut self.written);
        l.pending.extend(self.written.iter().filter_map(|k| l.by_prop.get(k)).flatten());
        facts.take_written(crate::render::FLOOK_SLOTS, &mut self.written);
        l.pending.extend(self.written.iter().filter_map(|k| l.by_fact.get(k)).flatten());
        l.pending.extend(&l.by_text);
        l.pending.extend(forced.map(|i| i as u32));
    }

    pub(crate) fn next_to_look(&mut self) -> Option<usize> {
        self.to_look.as_mut()?.pending.pop_first().map(|i| i as usize)
    }

    /// That slot is not as its condition says yet, or may not be next round: it is looked at again then.
    pub(crate) fn look_again(&mut self, i: usize) {
        if let Some(l) = &mut self.to_look { l.again.push(i as u32); }
    }

    /// A look ends: those to look at again wait for the next.
    pub(crate) fn looked(&mut self) {
        if let Some(l) = &mut self.to_look { l.pending.extend(l.again.drain(..)); }
    }

    pub(crate) fn is_to_look(&self, i: usize) -> bool {
        self.to_look.as_ref().is_some_and(|l| l.pending.contains(&(i as u32)))
    }

    /// A slot attached, or a site just made: looked at in the next look.
    pub(crate) fn slot_came(&mut self, scene: &Scene, i: usize) {
        if let Some(l) = &mut self.to_look { l.come(i, &scene.lazy.slots[i]); }
    }

    /// A row let go, or a site with its row: no look goes through it.
    pub(crate) fn slot_gone(&mut self, i: usize) {
        if let Some(l) = &mut self.to_look { l.gone(i); }
    }

    /// The slots are not what they were: all of them are looked at again.
    pub fn recheck(&mut self) {
        self.reads = None;
        self.reads_fixed = None;
        self.to_look = None;
    }

    fn new_site(&mut self, scene: &mut Scene, parent: usize, ordinal: u32, site: LazySlot) -> usize {
        let i = if let Some(i) = self.free_sites.pop() {
            scene.lazy.slots[i] = site;
            i
        } else {
            scene.lazy.slots.push(site);
            self.slots.push(SlotState::default());
            self.slots.len() - 1
        };
        self.slots[i].parent = Some(parent);
        self.slots[i].site = ordinal;
        i
    }

    pub fn make_sites(&mut self, scene: &mut Scene, parent: usize) {
        // (A unit's instance chosen by a value: the candidate it was stamped from.)
        let chosen = (scene.lazy.slots[parent].instance.is_some() || self.slots[parent].choice.is_some()).then(|| self.stamped_as(scene, parent));
        let l = &mut scene.lazy;
        let row = chosen.as_ref().unwrap_or(&l.slots[parent]);
        let proto = self.slots[parent].proto.filter(|_| chosen.is_some()).unwrap_or(row.proto);
        let Some(sites) = l.nested.get(&proto) else { return };
        let mut reloc = ProtoReloc::new(&l.protos[proto as usize], row, self.slots[parent].block.as_ref().unwrap());
        let mut made: Vec<_> = sites.iter().map(|s| reloc.child(s, l.protos.get(s.proto as usize).map(|p| &**p))).collect();
        // Each one its own images where they show what it is mounted with (`own_images_for`).
        for site in &mut made {
            if let Some(i) = &site.instance {
                let tag = crate::units::mount::mount_tag(&i.name);
                if let Some(reads) = scene.lazy.mount_images.get(&site.proto).cloned() {
                    crate::units::mount::own_images_for(scene, &reads, &tag, &site.row_texts, &mut site.row_images);
                }
            }
            for c in &mut site.choices {
                let tag = crate::units::mount::mount_tag(&c.name);
                if let Some(reads) = scene.lazy.mount_images.get(&c.proto).cloned() {
                    crate::units::mount::own_images_for(scene, &reads, &tag, &c.row_texts, &mut c.row_images);
                }
            }
        }
        for (ordinal, site) in made.into_iter().enumerate() {
            let i = self.new_site(scene, parent, ordinal as u32, site);
            self.slots[parent].children.push(i);
            self.slot_came(scene, i);
        }
        self.reads = None;
    }

    fn free_site(&mut self, scene: &mut Scene, i: usize) {
        debug_assert!(self.slots[i].block.is_none());
        self.slots[i] = SlotState::default();
        let site = &mut scene.lazy.slots[i];
        site.when = Expr::K(0.0);
        site.selector = None;
        site.text_selector = None;
        site.choices.clear();
        site.instance = None;
        site.part = false;
        for of in [&mut site.row_props, &mut site.row_facts, &mut site.row_texts, &mut site.row_images] {
            *of = Vec::new();
        }
        self.slot_gone(i);
        self.reads = None;
        self.free_sites.push(i);
    }

    /// The sites of an instance let go, and what it hid (their blocks gone already).
    pub fn drop_sites(&mut self, scene: &mut Scene, parent: usize) {
        for i in std::mem::take(&mut self.slots[parent].children) {
            self.free_site(scene, i);
            self.reads = None;
        }
        for part in std::mem::take(&mut self.slots[parent].parts) {
            if let Some(i) = part.slot {
                self.free_site(scene, i);
            }
        }
        self.with_parts.retain(|i| *i != parent);
    }

    /// The slot as its block was stamped from it: for a mount chosen by a value, its candidate's.
    fn stamped_as(&self, scene: &Scene, i: usize) -> LazySlot {
        let slot = &scene.lazy.slots[i];
        let Some(c) = self.slots[i].choice.and_then(|k| scene.lazy.choices(slot).get(k)) else { return slot.clone() };
        let mut s = slot.for_choice(c);
        if slot.choice_set.is_some() {
            s.instance.as_mut().unwrap().row = c.row.map(|_| slot.row_k);
        }
        s
    }

    /// What the instance just attached at `i` hides: when each part of it is to be there.
    pub(crate) fn make_parts(&mut self, scene: &mut Scene, i: usize, slot: &LazySlot, c: Ctx) {
        let proto = scene.lazy.protos[self.slots[i].proto.unwrap() as usize].clone();
        if proto.parts.is_empty() {
            return;
        }
        let block = self.slots[i].block.clone().unwrap();
        let mut reloc = ProtoReloc::new(&proto, slot, &block);
        let parts: Vec<PartAt> = proto.parts.iter().map(|p| PartAt { when: reloc.expr(&p.when), slot: None, came: false }).collect();
        let (mut props, mut facts) = (Vec::new(), Vec::new());
        for p in &parts {
            p.when.inputs(&mut props, &mut facts);
        }
        for (ids, bits) in [(props, &mut self.parts_read.0), (facts, &mut self.parts_read.1)] {
            for k in ids {
                let w = k as usize >> 6;
                if bits.len() <= w {
                    bits.resize(w + 1, 0);
                }
                bits[w] |= 1 << (k & 63);
            }
        }
        self.slots[i].parts = parts;
        self.with_parts.push(i);
        self.ask_parts_of(scene, i, c);
    }

    /// Gives a slot to each part of `i` that has something to show and none (`asked`).
    fn ask_parts_of(&mut self, scene: &mut Scene, i: usize, c: Ctx) {
        let wants: Vec<usize> = self.slots[i].parts.iter().enumerate().filter(|(_, p)| p.slot.is_none() && p.when.eval(c) != 0.0).map(|(k, _)| k).collect();
        if wants.is_empty() {
            return;
        }
        let slot = self.stamped_as(scene, i);
        let proto = scene.lazy.protos[self.slots[i].proto.unwrap() as usize].clone();
        let block = self.slots[i].block.clone().unwrap();
        let mut reloc = ProtoReloc::new(&proto, &slot, &block);
        for k in wants {
            let part = &proto.parts[k];
            let when = Expr::Gt(Expr::Abs(self.slots[i].parts[k].when.clone().into()).into(), 0.0.into());
            let id = scene.lazy.part_ids[&(Arc::as_ptr(&part.proto) as usize)];
            if let Some(reads) = &mut self.reads {
                when.inputs(reads, &mut Vec::new());
                reads.sort_unstable();
                reads.dedup();
            }
            let site = reloc.part(part, id, when);
            let s = self.new_site(scene, i, PART | k as u32, site);
            self.slots[i].parts[k].slot = Some(s);
            self.asked.push(s);
            self.slot_came(scene, s);
        }
    }

    /// Looks at what the attached instances hide, when something their conditions read was written:
    /// what is to be seen now is given a slot (`take_asked`). Whether any was.
    pub(crate) fn ask_parts(&mut self, scene: &mut Scene, props: &mut crate::render::Props, facts: &mut crate::render::Facts) -> bool {
        if self.with_parts.is_empty() {
            return false;
        }
        let touched = |bits: &[u64], written: &[u32]| written.iter().any(|k| bits.get(*k as usize >> 6).is_some_and(|w| w >> (k & 63) & 1 != 0));
        props.take_written(crate::render::LOOK_PARTS, &mut self.written);
        let mut any = touched(&self.parts_read.0, &self.written);
        facts.take_written(crate::render::FLOOK_PARTS, &mut self.written);
        any |= touched(&self.parts_read.1, &self.written);
        if any {
            let c = Ctx { props, facts, seen: None };
            for i in self.with_parts.clone() {
                self.ask_parts_of(scene, i, c);
            }
        }
        !self.asked.is_empty()
    }

    /// (Checking.) Whether a part has something to show and is not there.
    pub(crate) fn hides_what_shows(&self, c: Ctx) -> bool {
        self.with_parts.iter().flat_map(|i| &self.slots[*i].parts).any(|p| p.slot.is_none() && p.when.eval(c) != 0.0)
    }

    /// The parts given a slot since the last time, the first one last.
    pub fn take_asked(&mut self) -> Vec<usize> {
        let mut v = std::mem::take(&mut self.asked);
        v.reverse();
        v
    }

    /// A part hidden long enough: its slot is given back, its row keeps when it is to be there.
    pub fn drop_part(&mut self, scene: &mut Scene, i: usize) {
        let (Some(parent), ordinal) = (self.slots[i].parent, self.slots[i].site & !PART) else { return };
        if let Some(p) = self.slots[parent].parts.get_mut(ordinal as usize) {
            p.slot = None;
        }
        self.free_site(scene, i);
    }

    /// What an instance swapped for a new compile of its unit had (`carry`), for a part of it that
    /// comes in for the first time since.
    pub(crate) fn carried_part(&mut self, scene: &Scene, i: usize) -> Option<Arc<Carried>> {
        let (parent, ordinal) = (self.slots[i].parent?, self.slots[i].site & !PART);
        let first = !std::mem::replace(&mut self.slots[parent].parts.get_mut(ordinal as usize)?.came, true);
        let of = self.cut_from(scene, i);
        self.carry.get(&of).filter(|_| first).cloned()
    }

    /// The slots right inside `i`: its sites, and what it hides that is there.
    pub fn inside(&self, i: usize) -> impl Iterator<Item = usize> + '_ {
        let st = &self.slots[i];
        st.children.iter().copied().chain(st.parts.iter().filter_map(|p| p.slot))
    }

    /// Every slot inside `i`, each after those inside it.
    pub fn all_inside(&self, i: usize) -> Vec<usize> {
        let mut out = Vec::new();
        for k in self.inside(i) {
            out.extend(self.all_inside(k));
            out.push(k);
        }
        out
    }

    /// Whether that row, or something inside it, moves by itself: `moving`, what does in the drawing.
    pub(crate) fn moves(&self, scene: &Scene, row: usize, moving: &[u32]) -> bool {
        let all: Vec<usize> = self.all_inside(row).into_iter().chain([row]).collect();
        let clock: Vec<u32> = all.iter().flat_map(|&i| &self.slots[i].clock).copied().collect();
        let (mut props, mut facts) = (Vec::new(), Vec::new());
        all.iter().any(|&i| {
            let st = &self.slots[i];
            let drawn = |b: &SlotBlock| moving.get(moving.partition_point(|k| (*k as usize) < b.instrs.start)).is_some_and(|k| b.instrs.contains(&(*k as usize)));
            props.clear();
            facts.clear();
            // (What is there by the `time`: it comes and goes.)
            st.parts.iter().map(|p| &p.when).chain([&scene.lazy.slots[i].when]).for_each(|e| e.inputs(&mut props, &mut facts));
            st.by_clock || st.block.as_ref().is_some_and(drawn) || props.iter().any(|p| clock.contains(p))
        })
    }

    /// The instance a part was cut from, through the parts between.
    pub fn cut_from(&self, scene: &Scene, mut i: usize) -> usize {
        while scene.lazy.slots[i].part
            && let Some(p) = self.slots[i].parent
        {
            i = p;
        }
        i
    }

    /// The zone that is the `rel`th of the whole prototype of the instance at `i`, if it is there.
    pub fn zone_of(&self, scene: &Scene, i: usize, rel: u32) -> Option<usize> {
        let st = &self.slots[i];
        let block = st.block.as_ref()?;
        match &scene.lazy.protos[st.proto? as usize].own {
            None => Some(block.zones.start + rel as usize).filter(|k| *k < block.zones.end),
            Some(own) => match own.zone(rel) {
                Some(k) => Some(block.zones.start + k as usize),
                None => st.parts.iter().filter_map(|p| p.slot).find_map(|k| self.zone_of(scene, k, rel)),
            },
        }
    }

    /// Its place among what its parent keeps.
    fn order_in(&self, parent: usize, i: usize) -> u32 {
        match self.slots[i].site {
            part if part & PART != 0 => part,
            _ => self.slots[parent].children.iter().position(|&c| c == i).map_or(!PART, |k| k as u32),
        }
    }

    /// What an instance had of its own when it is let go (§14 B): the facts a rule changed and the
    /// properties left away from where they started, by their place in the prototype, and the same
    /// for what is attached inside it. Called before its block is detached. What is inside another
    /// keeps its state in its parent's, which outlives its slot.
    pub(crate) fn keep_state(&mut self, scene: &Scene, i: usize, props: &crate::render::Props, facts: &[f32]) {
        let own = self.snapshot(scene, i, props, facts);
        let Some(parent) = self.slots[i].parent else {
            self.slots[i].kept = own.map(Box::new);
            return;
        };
        let Some(own) = own else { return };
        let proto = self.slots[parent].proto.unwrap_or(0);
        let kept = self.slots[parent].kept.get_or_insert_with(|| Box::new(Kept { proto, ..Default::default() }));
        kept.children.retain(|c| c.order != own.order || c.proto != own.proto);
        kept.children.push(own);
    }

    /// A slot's attached block and all inside it, as what it has of its own: nothing, when it is all
    /// as it started.
    fn snapshot(&mut self, scene: &Scene, i: usize, props: &crate::render::Props, facts: &[f32]) -> Option<Kept> {
        let block = self.slots[i].block.clone()?;
        let proto = self.slots[i].proto?;
        let order = self.slots[i].parent.map_or(0, |p| self.order_in(p, i));
        let mut kept = Kept { proto, order, ..Default::default() };
        let made = self.worked_out.entry(proto).or_insert_with(|| Arc::new(worked_out(&scene.lazy.protos[proto as usize]))).clone();
        for (k, j) in block.props.clone().enumerate() {
            let a = &props[j];
            let base = scene.props[j].1;
            if !made[k] && (a.x.to_bits() != base.to_bits() || a.v != 0.0 || a.target.to_bits() != base.to_bits()) {
                kept.props.push((k as u32, a.x, a.v, a.target));
            }
        }
        for (k, j) in block.facts.clone().enumerate() {
            if facts[j].to_bits() != scene.facts[j].1.to_bits() {
                kept.facts.push((k as u32, facts[j]));
            }
        }
        // What was kept before stays for what is not attached now (a piece that hid on its own and
        // has not come back): the newest wins for the same place and prototype.
        if let Some(before) = self.slots[i].kept.take() {
            kept.children = before.children;
        }
        for c in self.inside(i).collect::<Vec<_>>() {
            if self.slots[c].block.is_none() {
                continue;
            }
            let (order, proto) = (self.order_in(i, c), self.slots[c].proto);
            kept.children.retain(|k| k.order != order || Some(k.proto) != proto);
            kept.children.extend(self.snapshot(scene, c, props, facts));
        }
        kept.props.shrink_to_fit();
        kept.facts.shrink_to_fit();
        kept.children.shrink_to_fit();
        (!kept.props.is_empty() || !kept.facts.is_empty() || !kept.children.is_empty()).then_some(kept)
    }

    /// Records the zones of the block about to be let go, by their place in its whole prototype: an
    /// order naming one of them is answered from this while the row is away (`--say`). A site inside
    /// a row also leaves its names with its row, by its place among the row's sites and its prototype.
    pub fn remember_zones(&mut self, scene: &Scene, i: usize, block: &SlotBlock) {
        let Some(proto) = self.slots[i].proto else { return };
        let own = &scene.lazy.protos[proto as usize].own;
        let place = |k: usize| own.as_ref().map_or(k as u32, |o| o.zones[k]);
        let mut ids: Vec<(&'static str, u32)> = scene.zones[block.zones.clone()].iter().enumerate().map(|(k, z)| (z.id, place(k))).collect();
        let root = self.cut_from(scene, i);
        if own.is_some() {
            ids.extend(self.slots[root].zones.iter().filter(|z| own.as_ref().unwrap().zone(z.1).is_none()));
            ids.shrink_to_fit();
        }
        self.slots[root].zones = ids;
        if root == i && let Some(parent) = self.slots[i].parent {
            let order = self.order_in(parent, i);
            let ids = std::mem::take(&mut self.slots[i].zones);
            self.slots[parent].child_zones.retain(|c| c.0 != order);
            self.slots[parent].child_zones.push((order, proto, ids));
        }
    }

    /// Gives an instance back what it had when it was let go, when it comes back the same prototype
    /// (one inside another, from what its parent keeps for its place). What was inside it waits for
    /// what comes in there.
    pub(crate) fn restore_state(&mut self, i: usize, block: &SlotBlock, proto: u32, props: &mut crate::render::Props, facts: &mut crate::render::Facts) {
        let kept = match self.slots[i].parent {
            None => self.slots[i].kept.take().filter(|k| k.proto == proto).map(|k| *k),
            Some(parent) => {
                let order = self.order_in(parent, i);
                let Some(of) = self.slots[parent].kept.as_mut() else { return };
                let Some(k) = of.children.iter().position(|c| c.order == order && c.proto == proto) else { return };
                let mine = of.children.remove(k);
                if of.children.is_empty() { self.slots[parent].kept = None; }
                Some(mine)
            }
        };
        let Some(kept) = kept else { return };
        for &(k, x, v, target) in &kept.props {
            let j = block.props.start + k as usize;
            if j < block.props.end {
                let a = &mut props[j];
                a.x = x;
                a.v = v;
                a.target = target;
            }
        }
        for &(k, v) in &kept.facts {
            let j = block.facts.start + k as usize;
            if j < block.facts.end { facts[j] = v; }
        }
        if !kept.children.is_empty() {
            self.slots[i].kept = Some(Box::new(Kept { proto, children: kept.children, ..Default::default() }));
        }
    }

    pub fn relocate_bindings(&self, scene: &Scene, i: usize, b: &mut crate::units::mount::Bindings) {
        let Some(parent) = self.slots[i].parent else { return };
        let row = &scene.lazy.slots[parent];
        let r = ProtoReloc::new(&scene.lazy.protos[row.proto as usize], row, self.slots[parent].block.as_ref().unwrap());
        for (_, p) in &mut b.params { *p = r.prop(*p); }
        for (_, f) in &mut b.facts { *f = r.fact(*f); }
        for (_, t) in &mut b.texts { *t = r.text(*t); }
        for (_, t) in &mut b.images { *t = r.image(*t); }
        for (_, s) in &mut b.signals { *s = r.signal(*s); }
    }

    /// Splice what is inside each instance within its range, including the boundary after its last rule.
    fn order(&self, scene: &Scene, base: usize, at: fn(&LazySlot) -> usize, range: fn(&SlotBlock) -> Range<usize>, whole: Option<fn(&cut::Own) -> &[u32]>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut start = 0;
        let mut roots: Vec<_> = self.slots.iter().enumerate().filter(|(_, s)| s.block.is_some() && s.parent.is_none()).map(|(i, _)| i).collect();
        roots.sort_by_key(|&i| at(&scene.lazy.slots[i]));
        for i in roots {
            let place = at(&scene.lazy.slots[i]);
            out.extend(start..place);
            start = place;
            self.splice(scene, i, at, range, whole, &mut out);
        }
        out.extend(start..base);
        out
    }

    /// `whole`: where those of a cut instance were in the whole prototype's list, for what its parts
    /// have is gone through in that order, among the rest (`None`: each part's in one go).
    fn splice(&self, scene: &Scene, i: usize, at: fn(&LazySlot) -> usize, range: fn(&SlotBlock) -> Range<usize>, whole: Option<fn(&cut::Own) -> &[u32]>, out: &mut Vec<usize>) {
        let st = &self.slots[i];
        let Some(block) = &st.block else { return };
        let block = range(block);
        let own = |i: usize| self.slots[i].proto.and_then(|p| scene.lazy.protos[p as usize].own.as_deref());
        if let (Some(whole), Some(mine)) = (whole, own(i))
            && st.parts.iter().any(|p| p.slot.is_some())
        {
            let mut all: Vec<(u32, bool, usize)> = Vec::new();
            for &j in &st.children {
                let before = at(&scene.lazy.slots[j]) - block.start;
                all.push((whole(mine).get(before).copied().unwrap_or(u32::MAX), false, j));
            }
            let mut family = vec![i];
            while let Some(j) = family.pop() {
                if let (Some(b), Some(own)) = (&self.slots[j].block, own(j)) {
                    all.extend(whole(own).iter().zip(range(b)).map(|(w, k)| (*w, true, k)));
                }
                family.extend(self.slots[j].parts.iter().filter_map(|p| p.slot));
            }
            all.sort_by_key(|x| (x.0, x.1));
            for (_, its, k) in all {
                if its {
                    out.push(k);
                } else {
                    self.splice(scene, k, at, range, Some(whole), out);
                }
            }
            return;
        }
        let mut k = block.start;
        let mut inside: Vec<usize> = self.inside(i).filter(|&j| self.slots[j].block.is_some()).collect();
        inside.sort_by_key(|&j| at(&scene.lazy.slots[j]));
        for j in inside {
            let before = at(&scene.lazy.slots[j]);
            out.extend(k..before);
            self.splice(scene, j, at, range, whole, out);
            k = before;
        }
        out.extend(k..block.end);
    }

    /// The behaviors of an instance and of all inside it, in their order.
    pub fn behaviors_of(&self, scene: &Scene, i: usize) -> Vec<usize> {
        let mut out = Vec::new();
        self.splice(scene, i, |s| s.at_behavior, |b| b.behaviors.clone(), Some(|o| &o.behaviors), &mut out);
        out
    }

    pub fn active(&self) -> bool {
        !self.slots.is_empty()
    }

    pub fn has_tail_parts(&self, scene: &Scene) -> bool {
        !scene.lazy.is_empty() && (scene.instrs.len() > scene.lazy.base_instrs || self.slots.iter().any(|s| s.block.is_some()))
    }

    /// What the attached instances whose site is inside `away` (ranges of the scene's instructions: a
    /// page asleep, a surface closed) hold of the scene's lists. An instance's instructions are in the
    /// tail, outside the ranges that its site is inside of, so what sleeps by its range alone would
    /// leave them drawn (at the corner of the window: its group's move, clip and opacity asleep, the unit
    /// not), its zones alive and its rules going.
    ///
    /// And a mounted unit whose `while` no longer holds: it stays attached until it is let go (a grace
    /// time, so that coming back is instant), and until then it is not there either. Drawn meanwhile,
    /// a page of ola's settings stayed painted over the next one chosen, and the pieces «lo construido»
    /// had shown stayed over everything.
    pub fn held_in(&self, scene: &Scene, away: &[Range<usize>], c: crate::scene::Ctx) -> Held {
        let mut held = Held::default();
        if !self.active() {
            return held;
        }
        let inside = |k: usize| away.iter().any(|r| r.contains(&k));
        for (i, st) in self.slots.iter().enumerate() {
            if st.block.is_none() {
                continue;
            }
            let slot = &scene.lazy.slots[i];
            let site_away = st.parent.is_none() && inside(slot.at_instr);
            let let_go = slot.instance.is_some() && !slot.part && !slot.when.is_true(c);
            if !site_away && !let_go {
                continue;
            }
            for b in self.all_inside(i).into_iter().chain([i]).filter_map(|k| self.slots[k].block.as_ref()) {
                if !b.instrs.is_empty() { held.instrs.push(b.instrs.clone()); }
                if !b.behaviors.is_empty() { held.behaviors.push(b.behaviors.clone()); }
                if !b.rules.is_empty() { held.rules.push(b.rules.clone()); }
            }
        }
        held
    }

    /// Rebuilds detached hole ranges and spliced behavior/rule orders after an attach or detach.
    pub fn rebuild_orders(&mut self, scene: &Scene) {
        self.detached_instrs.clear();
        self.detached_behaviors.clear();
        self.detached_rules.clear();
        for fl in &self.free_lists {
            for b in fl {
                if !b.instrs.is_empty() {
                    self.detached_instrs.push(b.instrs.clone());
                }
                if !b.behaviors.is_empty() {
                    self.detached_behaviors.push(b.behaviors.clone());
                }
                if !b.rules.is_empty() {
                    self.detached_rules.push(b.rules.clone());
                }
            }
        }
        let behaviors = self.order(scene, scene.lazy.base_behaviors, |s| s.at_behavior, |b| b.behaviors.clone(), Some(|o| &o.behaviors));
        let rules = self.order(scene, scene.lazy.base_rules, |s| s.at_rule, |b| b.rules.clone(), Some(|o| &o.rules));
        self.behavior_order = Some(behaviors.into_iter().map(|i| i as u32).collect());
        self.rule_order = Some(rules.into_iter().map(|i| i as u32).collect());
        self.generation += 1;
    }

    /// Computes the spliced instruction walking order and `zone_rank` (with `z:` applied over
    /// the spliced order). Detached holes are omitted from `order` so `compose` never visits them.
    pub fn arrange(&self, scene: &Scene, c: Ctx) -> Option<ZArrangement> {
        if !self.has_tail_parts(scene) {
            return scene.z_arrange(c);
        }
        let raw_order = self.order(scene, scene.lazy.base_instrs, |s| s.at_instr, |b| b.instrs.clone(), None);

        // Map each instruction index to its position in `raw_order` (usize::MAX if detached).
        let mut raw_pos = vec![usize::MAX; scene.instrs.len()];
        for (p, &idx) in raw_order.iter().enumerate() {
            raw_pos[idx] = p;
        }

        // Active `z:` blocks (non-empty and not in a detached hole), mapped to `raw_order` spans.
        let active_zblocks: Vec<(usize, Range<usize>, u32)> = scene
            .zblocks
            .iter()
            .enumerate()
            .filter_map(|(k, b)| {
                if b.range.is_empty() {
                    return None;
                }
                let s = *raw_pos.get(b.range.start)?;
                let e_last = *raw_pos.get(b.range.end.checked_sub(1)?)?;
                if s == usize::MAX || e_last == usize::MAX || e_last < s {
                    return None;
                }
                Some((k, s..e_last + 1, b.parent))
            })
            .collect();

        if active_zblocks.is_empty() {
            let zone_rank = scene
                .zones
                .iter()
                .enumerate()
                .map(|(k, z)| {
                    let p = raw_pos.get(z.at).copied().unwrap_or(usize::MAX);
                    (p, 0u8, k)
                })
                .collect();
            return Some(ZArrangement { order: raw_order.into(), zone_rank: Arc::new(zone_rank) });
        }

        // Apply `z_arrange` in `raw_order` position space, then translate back through `raw_order`.
        let m = raw_order.len();
        let mut rank = vec![0usize; scene.zblocks.len()];
        let mut set_start = vec![0usize; scene.zblocks.len()];
        // The groups by their parent, each set of siblings in the order they were declared.
        let mut by_parent: Vec<usize> = (0..active_zblocks.len()).collect();
        by_parent.sort_by_key(|&a| active_zblocks[a].2);
        // For each place, what is drawn there (one more than its place in `drawn`) and where the group
        // that starts there ends.
        let mut drawn_at = vec![0u32; m + 1];
        let mut drawn: Vec<Vec<Range<usize>>> = Vec::new();
        let mut ends = vec![0u32; m + 1];
        for (_, r, _) in &active_zblocks {
            ends[r.start] = r.end as u32;
        }
        for set in by_parent.chunk_by(|&a, &b| active_zblocks[a].2 == active_zblocks[b].2) {
            // (As they are drawn: what comes in later has its groups after the others' in the list.)
            let mut set: Vec<(f32, usize, Range<usize>)> = set.iter().map(|&a| (scene.zblocks[active_zblocks[a].0].z.eval(c), active_zblocks[a].0, active_zblocks[a].1.clone())).collect();
            set.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.2.start.cmp(&b.2.start)).then(a.1.cmp(&b.1)));
            let mut at = 0usize;
            for (r, (_, k, span)) in set.into_iter().enumerate() {
                rank[k] = r;
                at = at.max(span.start);
                set_start[k] = at;
                if drawn_at[at] == 0 {
                    drawn.push(Vec::new());
                    drawn_at[at] = drawn.len() as u32;
                }
                drawn[drawn_at[at] as usize - 1].push(span);
            }
        }
        let mut order = Vec::with_capacity(m);
        let mut i = 0;
        while i <= m {
            if drawn_at[i] != 0 {
                for span in &drawn[drawn_at[i] as usize - 1] {
                    order.extend_from_slice(&raw_order[span.clone()]);
                }
            }
            if i == m {
                break;
            }
            match ends[i] {
                0 => {
                    order.push(raw_order[i]);
                    i += 1;
                }
                end => i = (end as usize).max(i + 1),
            }
        }
        let mut span_start_of = vec![usize::MAX; scene.zblocks.len()];
        for (k, r, _) in &active_zblocks {
            span_start_of[*k] = r.start;
        }
        let zone_rank = scene
            .zones
            .iter()
            .enumerate()
            .map(|(k, z)| {
                let p = raw_pos.get(z.at).copied().unwrap_or(usize::MAX);
                if p == usize::MAX {
                    return (usize::MAX, 0, k);
                }
                match z.zblock.and_then(|b| span_start_of.get(b as usize).filter(|s| **s != usize::MAX).map(|&s| (b as usize, s))) {
                    Some((b, s)) => (set_start[b], 1, rank[b] * 1_000_000 + p.saturating_sub(s)),
                    None => (p, 0, k),
                }
            })
            .collect();
        Some(ZArrangement { order: order.into(), zone_rank: Arc::new(zone_rank) })
    }

    /// Allocates a `SlotBlock` for prototype `proto_idx` (reusing from its free list if non-empty,
    /// otherwise reserving new tail ranges on `scene`). Returns `(block, reused)`.
    pub fn alloc_block(&mut self, scene: &mut Scene, proto_idx: usize) -> (SlotBlock, bool) {
        if let Some(block) = self.free_lists[proto_idx].pop() {
            self.total_reuses += 1;
            return (block, true);
        }
        let p = &scene.lazy.protos[proto_idx];
        let block = SlotBlock {
            instrs: scene.instrs.len()..scene.instrs.len() + p.instrs.len(),
            props: scene.props.len()..scene.props.len() + p.props.len(),
            behaviors: scene.behaviors.len()..scene.behaviors.len() + p.behaviors.len(),
            zones: scene.zones.len()..scene.zones.len() + p.zones.len(),
            rules: scene.rules.len()..scene.rules.len() + p.rules.len(),
            zblocks: scene.zblocks.len()..scene.zblocks.len() + p.zblocks.len(),
            zone_springs: scene.zone_springs.len()..scene.zone_springs.len() + p.zone_springs.len(),
            facts: scene.facts.len()..scene.facts.len() + p.facts.len(),
            zparent_base: self.next_zparent,
            copies_base: self.next_copies,
        };
        self.next_zparent += p.zparent_span;
        self.next_copies += p.copies_span.max(1);
        (block, false)
    }

    /// Writes `stamped` into `scene` at `block` (either extending at tail or overwriting a reused hole).
    pub fn write_into_scene(scene: &mut Scene, block: &SlotBlock, reused: bool, stamped: Stamped) {
        if reused {
            for (dst, src) in scene.instrs[block.instrs.clone()].iter_mut().zip(stamped.instrs) {
                *dst = src;
            }
            for (dst, src) in scene.props[block.props.clone()].iter_mut().zip(stamped.props) {
                *dst = src;
            }
            for (dst, src) in scene.behaviors[block.behaviors.clone()].iter_mut().zip(stamped.behaviors) {
                *dst = src;
            }
            for (dst, src) in scene.zones[block.zones.clone()].iter_mut().zip(stamped.zones) {
                *dst = src;
            }
            for (dst, src) in scene.rules[block.rules.clone()].iter_mut().zip(stamped.rules) {
                *dst = src;
            }
            for (dst, src) in scene.zblocks[block.zblocks.clone()].iter_mut().zip(stamped.zblocks) {
                *dst = src;
            }
            for (dst, src) in scene.zone_springs[block.zone_springs.clone()].iter_mut().zip(stamped.zone_springs) {
                *dst = src;
            }
            for (dst, src) in scene.facts[block.facts.clone()].iter_mut().zip(stamped.facts) {
                *dst = src;
            }
        } else {
            scene.instrs.extend(stamped.instrs);
            scene.props.extend(stamped.props);
            scene.behaviors.extend(stamped.behaviors);
            scene.zones.extend(stamped.zones);
            scene.rules.extend(stamped.rules);
            scene.zblocks.extend(stamped.zblocks);
            scene.zone_springs.extend(stamped.zone_springs);
            scene.facts.extend(stamped.facts);
        }
    }

    /// Clears a detached `SlotBlock` in `scene` to lightweight inactive placeholders so its
    /// payloads are freed immediately while its indices stay reserved in the free list.
    pub fn clear_in_scene(scene: &mut Scene, block: &SlotBlock) {
        for i in &mut scene.instrs[block.instrs.clone()] {
            *i = Instr::Opacity(None);
        }
        for z in &mut scene.zones[block.zones.clone()] {
            z.active = Expr::K(0.0);
            z.under = Arc::new(Vec::new());
            z.scrolls = None;
            z.within = None;
            z.zblock = None;
            z.label = None;
            z.rare = None;
        }
        for b in &mut scene.behaviors[block.behaviors.clone()] {
            *b = Behavior::Bind { prop: PropId(0), to: Expr::K(0.0) };
        }
        for r in &mut scene.rules[block.rules.clone()] {
            r.when = Trigger::FocusGained;
            r.guard = Some(Expr::K(0.0));
            r.effects.clear();
        }
        for zb in &mut scene.zblocks[block.zblocks.clone()] {
            zb.range = 0..0;
            zb.z = Expr::K(0.0);
        }
        for zs in &mut scene.zone_springs[block.zone_springs.clone()] {
            *zs = (ZoneId(u32::MAX), PropId(0), PropId(0));
        }
    }

    /// Whether what is stamped adds up: every list's tail past the scene as read is made of the
    /// blocks attached and those in the free lists, none overlapping, each the size of its proto.
    /// `Ok((attached, free))`. Asked after each change when `PLEAMAR_LAZY_CHECK` is set (tests).
    pub fn check(&self, scene: &Scene) -> Result<(usize, usize), String> {
        let l = &scene.lazy;
        let mut blocks: Vec<(usize, &SlotBlock)> = Vec::new();
        for (i, st) in self.slots.iter().enumerate() {
            if let Some(b) = &st.block {
                blocks.push((st.proto.unwrap_or(l.slots[i].proto) as usize, b));
            }
        }
        let attached = blocks.len();
        for (p, fl) in self.free_lists.iter().enumerate() {
            blocks.extend(fl.iter().map(|b| (p, b)));
        }
        let free = blocks.len() - attached;
        type Of = fn(&SlotBlock) -> Range<usize>;
        let lists: [(&str, usize, usize, Of, fn(&LazyProto) -> usize); 8] = [
            ("instrs", l.base_instrs, scene.instrs.len(), |b| b.instrs.clone(), |p| p.instrs.len()),
            ("props", l.base_props, scene.props.len(), |b| b.props.clone(), |p| p.props.len()),
            ("behaviors", l.base_behaviors, scene.behaviors.len(), |b| b.behaviors.clone(), |p| p.behaviors.len()),
            ("zones", l.base_zones, scene.zones.len(), |b| b.zones.clone(), |p| p.zones.len()),
            ("rules", l.base_rules, scene.rules.len(), |b| b.rules.clone(), |p| p.rules.len()),
            ("zblocks", l.base_zblocks, scene.zblocks.len(), |b| b.zblocks.clone(), |p| p.zblocks.len()),
            ("zone_springs", l.base_zone_springs, scene.zone_springs.len(), |b| b.zone_springs.clone(), |p| p.zone_springs.len()),
            ("facts", l.base_facts, scene.facts.len(), |b| b.facts.clone(), |p| p.facts.len()),
        ];
        for (name, base, len, of, size) in lists {
            let mut spans: Vec<Range<usize>> = Vec::with_capacity(blocks.len());
            for &(p, b) in &blocks {
                let r = of(b);
                if r.len() != size(&l.protos[p]) {
                    return Err(format!("a block of proto {p} has {} {name}, its proto {}", r.len(), size(&l.protos[p])));
                }
                if !r.is_empty() {
                    spans.push(r);
                }
            }
            spans.sort_by_key(|r| r.start);
            let mut at = base;
            for r in spans {
                if r.start != at {
                    return Err(format!("{name}: a block at {}..{} where {at} was expected (base {base}, {len} in all)", r.start, r.end));
                }
                at = r.end;
            }
            if at != len {
                return Err(format!("{name}: blocks end at {at}, the scene has {len} (base {base})"));
            }
        }
        if self.slots.len() != l.slots.len() {
            return Err(format!("{} slot states for {} slots", self.slots.len(), l.slots.len()));
        }
        Ok((attached, free))
    }

    /// Grace duration before a hidden instance is detached.
    pub fn grace() -> Duration {
        Duration::from_secs_f32(keep_secs())
    }
}
