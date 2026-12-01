use super::namespace::{value_weight, Address, Argument, Method, Outgoing};
use golden_core::{
    edit::{Edit, EditQueue, NodeTree},
    node::{DeclId, Folder, Node, NodeId},
    parameter::{
        ParamValue, Parameter, ParameterChangeCheck, ParameterConstraints, ParameterEnumOption, ParameterEventBehaviour,
    },
    process_ctx::{ProcessCtx, ProcessTreeSnapshot},
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const ROOT: &str = "oscquery_root";
const ADDRESS: &str = "oscquery_address:";
const ARGUMENT: &str = "oscquery_argument:";
const EXCLUSION: &str = "oscquery_exclusion:";
const LISTEN: &str = "oscquery_listen";
const EXCLUDE: &str = "oscquery_exclude";
const RESTORE: &str = "oscquery_restore";

#[derive(Default)]
pub(super) struct Bindings {
    pub paths: BTreeMap<String, Target>,
    pub arguments: HashMap<NodeId, String>,
    pub listeners: HashSet<NodeId>,
    pub exclusions: HashMap<NodeId, String>,
    pub subscribed: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Target {
    pub args: Vec<NodeId>,
    pub listen: Option<NodeId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Values {
    Remote,
    Local,
    Poll,
    Keep,
}

pub(super) fn listen_options() -> Vec<ParameterEnumOption> {
    options(&[("inherit", "Inherit"), ("on", "Listen"), ("off", "Ignore")])
}

pub(super) fn options(values: &[(&str, &str)]) -> Vec<ParameterEnumOption> {
    values
        .iter()
        .map(|(id, label)| ParameterEnumOption {
            variant_id: (*id).into(),
            value: ParamValue::Enum((*id).into()),
            label: (*label).into(),
            tags: Vec::new(),
            ordering: None,
        })
        .collect()
}

pub(super) fn address_at<'a>(root: &'a Address, path: &str) -> Option<&'a Address> {
    if path == "/" {
        return Some(root);
    }
    path.strip_prefix('/')?
        .split('/')
        .try_fold(root, |address, segment| address.children.get(segment))
}

pub(super) fn exclusion(snapshot: &ProcessTreeSnapshot, list: NodeId, path: &str) -> Option<NodeId> {
    snapshot.find_child_by_decl_id(list, &exclusion_id(path))
}

pub(super) fn restore_path(snapshot: &ProcessTreeSnapshot, list: Option<NodeId>, trigger: NodeId) -> Option<&str> {
    let node = snapshot.node(trigger)?;
    let parent = snapshot.node(node.parent?)?;
    if node.decl_id != RESTORE || parent.parent != list {
        return None;
    }
    let path = snapshot.find_child_by_decl_id(parent.id, "oscquery_path")?;
    match snapshot.node(path)?.param_value.as_ref()? {
        ParamValue::Str(path) => Some(path),
        _ => None,
    }
}

pub(super) fn add_exclusion(ctx: &mut ProcessCtx, list: NodeId, path: &str) {
    let mut folder = Folder::new_schema_owned(path);
    folder.node_data_mut().meta.decl_id = DeclId(exclusion_id(path));
    let path = property("OSC Address", "oscquery_path", ParamValue::Str(path.into()), true);
    let restore = trigger("Sync Branch", RESTORE, "Restore this branch to the synchronized tree.");
    ctx.add_child_tree(
        list,
        NodeTree::new(folder)
            .with_child(NodeTree::new(path))
            .with_child(restore),
        None,
    );
}

fn exclusion_id(path: &str) -> String {
    // Escaping separators keeps declaration lookup exact, including the parent path.
    format!("{EXCLUSION}{}", path.replace('%', "%25").replace('/', "%2F"))
}

pub(super) fn bind(snapshot: &ProcessTreeSnapshot, values: NodeId, root: &Address, listen_all: bool) -> Bindings {
    let mut bindings = Bindings::default();
    if let Some(id) = snapshot.find_child_by_decl_id(values, ROOT) {
        bind_address(snapshot, id, root, listen_all, &mut bindings);
    }
    bindings
}

fn bind_address(snapshot: &ProcessTreeSnapshot, id: NodeId, address: &Address, inherited: bool, result: &mut Bindings) {
    let listener = snapshot.find_child_by_decl_id(id, LISTEN);
    if let Some(listener) = listener {
        result.listeners.insert(listener);
    }
    if let Some(exclude) = snapshot.find_child_by_decl_id(id, EXCLUDE) {
        result.exclusions.insert(exclude, address.path.clone());
    }
    let listening = listen_value(snapshot, listener, inherited);
    let mut target = Target {
        listen: listener,
        ..Target::default()
    };
    if let Some(method) = &address.method {
        if let Some(args) = bound_args(snapshot, id, method) {
            if listening {
                result.subscribed.insert(address.path.clone());
            }
            for arg in &args {
                result.arguments.insert(*arg, address.path.clone());
            }
            target.args = args;
        }
    }
    result.paths.insert(address.path.clone(), target);
    for (name, child) in &address.children {
        if let Some(id) = snapshot.find_child_by_decl_id(id, &address_id(name)) {
            bind_address(snapshot, id, child, listening, result);
        }
    }
}

fn listen_value(snapshot: &ProcessTreeSnapshot, listener: Option<NodeId>, inherited: bool) -> bool {
    match listener
        .and_then(|id| snapshot.node(id))
        .and_then(|node| node.param_value.as_ref())
    {
        Some(ParamValue::Enum(value)) if value == "on" => true,
        Some(ParamValue::Enum(value)) if value == "off" => false,
        _ => inherited,
    }
}

pub(super) fn reconcile(
    source: NodeId,
    snapshot: &ProcessTreeSnapshot,
    values: NodeId,
    exclusions: NodeId,
    root: &Address,
    mode: Values,
    listen_all: bool,
) -> (EditQueue, Vec<Outgoing>) {
    let excluded = excluded(snapshot, exclusions).into_keys().collect();
    let mut plan = Plan {
        source,
        snapshot,
        excluded,
        mode,
        edits: EditQueue::new(),
        push: Vec::new(),
    };
    plan.address(values, None, root, listen_all);
    (plan.edits, plan.push)
}

fn excluded(snapshot: &ProcessTreeSnapshot, folder: NodeId) -> BTreeMap<String, NodeId> {
    snapshot
        .child_ids_slice(folder)
        .iter()
        .filter_map(|id| {
            let path = snapshot.find_child_by_decl_id(*id, "oscquery_path")?;
            let ParamValue::Str(path) = snapshot.node(path)?.param_value.as_ref()? else {
                return None;
            };
            Some((path.clone(), *id))
        })
        .collect()
}

struct Plan<'a> {
    source: NodeId,
    snapshot: &'a ProcessTreeSnapshot,
    excluded: BTreeSet<String>,
    mode: Values,
    edits: EditQueue,
    push: Vec<Outgoing>,
}

impl Plan<'_> {
    fn address(&mut self, parent: NodeId, name: Option<&str>, address: &Address, inherited: bool) {
        let decl_id = name.map_or_else(|| ROOT.to_owned(), address_id);
        let Some(id) = self.snapshot.find_child_by_decl_id(parent, &decl_id) else {
            self.insert(parent, address_tree(name, decl_id, address, &self.excluded));
            return;
        };
        let listening = listen_value(
            self.snapshot,
            self.snapshot.find_child_by_decl_id(id, LISTEN),
            inherited,
        );
        let is_branch = name.is_some() && address.is_container;
        match (is_branch, self.snapshot.find_child_by_decl_id(id, EXCLUDE)) {
            (true, None) => self.insert(id, exclude_trigger()),
            (false, Some(node)) => self.edits.push(Edit::RemoveNode { node }),
            _ => {}
        }
        let expected_args = address.method.as_ref().map(argument_ids).unwrap_or_default();
        for child in self.snapshot.child_ids_slice(id) {
            let Some(node) = self.snapshot.node(*child) else {
                continue;
            };
            if let Some(name) = node.decl_id.strip_prefix(ADDRESS) {
                if address
                    .children
                    .get(name)
                    .is_none_or(|child| self.excluded.contains(&child.path))
                {
                    self.edits.push(Edit::RemoveNode { node: *child });
                }
            } else if node.decl_id.starts_with(ARGUMENT) && !expected_args.contains(&node.decl_id) {
                self.edits.push(Edit::RemoveNode { node: *child });
            }
        }
        if let Some(method) = &address.method {
            self.method(id, &address.path, method, &expected_args, listening);
        }
        for (name, child) in &address.children {
            if !self.excluded.contains(&child.path) {
                self.address(id, Some(name), child, listening);
            }
        }
    }

    fn method(&mut self, id: NodeId, path: &str, method: &Method, keys: &[String], listening: bool) {
        let args = bound_args(self.snapshot, id, method);
        if self.mode == Values::Local && method.writable && !method.is_trigger() {
            if let Some(message) = args
                .as_ref()
                .and_then(|ids| message(self.snapshot, path, method, ids, None))
            {
                self.push.push(message);
            }
        }
        let pull = method.readable
            && (self.mode == Values::Remote
                || (self.mode == Values::Poll && listening)
                || (self.mode == Values::Local && !method.writable));
        if method.args.is_empty() {
            if self.snapshot.find_child_by_decl_id(id, &keys[0]).is_none() {
                self.insert(id, argument_tree(method, 0, &keys[0]));
            }
            return;
        }
        for (index, (arg, key)) in method.args.iter().zip(keys).enumerate() {
            let Some(node) = self.snapshot.find_child_by_decl_id(id, key) else {
                self.insert(id, argument_tree(method, index, key));
                continue;
            };
            if let Some(existing) = self.snapshot.node(node) {
                let expected = constraints(arg);
                if existing.param_constraints.as_ref() != Some(&expected) {
                    self.edits.push_from(
                        self.source,
                        Edit::SetParamConstraints {
                            node,
                            constraints: expected,
                        },
                    );
                }
                if pull {
                    if let Some(value) = arg
                        .initial
                        .as_ref()
                        .filter(|value| existing.param_value.as_ref() != Some(*value))
                    {
                        self.edits.push_from(
                            self.source,
                            Edit::SetParam {
                                node,
                                value: value.clone(),
                                behaviour: ParameterEventBehaviour::Append,
                            },
                        );
                    }
                }
            }
        }
    }

    fn insert(&mut self, parent: NodeId, tree: NodeTree) {
        self.edits.push(Edit::AddNodeTree {
            parent,
            prev_sibling: None,
            tree,
        });
    }
}

fn address_id(name: &str) -> String {
    format!("{ADDRESS}{name}")
}

fn address_tree(name: Option<&str>, decl_id: String, address: &Address, excluded: &BTreeSet<String>) -> NodeTree {
    let mut folder = Folder::new_schema_owned(name.unwrap_or("Remote"));
    folder.node_data_mut().meta.decl_id = DeclId(decl_id);
    if !address.description.is_empty() {
        folder.node_data_mut().meta.description = Some(address.description.clone());
    }
    let mut listen = property("Listen", LISTEN, ParamValue::Enum("inherit".into()), false);
    listen.constraints.enum_options = listen_options().into();
    listen.node_data_mut().meta.description =
        Some("Receive feedback at this address and its descendants. Descendants can override this setting.".into());
    let mut root = NodeTree::new(folder).with_child(NodeTree::new(listen));
    if name.is_some() && address.is_container {
        root.push_child(exclude_trigger());
    }
    if let Some(method) = &address.method {
        for (index, id) in argument_ids(method).iter().enumerate() {
            root.push_child(argument_tree(method, index, id));
        }
    }
    for (name, child) in &address.children {
        if !excluded.contains(&child.path) {
            root.push_child(address_tree(Some(name), address_id(name), child, excluded));
        }
    }
    root
}

fn exclude_trigger() -> NodeTree {
    trigger(
        "Exclude Branch",
        EXCLUDE,
        "Remove this branch and stop listening to its values. Restore it from Excluded Branches.",
    )
}

fn argument_ids(method: &Method) -> Vec<String> {
    let access = if method.writable { 'w' } else { 'r' };
    if method.args.is_empty() {
        return vec![format!("{ARGUMENT}{access}:trigger")];
    }
    method
        .args
        .iter()
        .enumerate()
        .map(|(index, arg)| format!("{ARGUMENT}{access}:{index}:{}", arg.tag))
        .collect()
}

fn bound_args(snapshot: &ProcessTreeSnapshot, id: NodeId, method: &Method) -> Option<Vec<NodeId>> {
    argument_ids(method)
        .iter()
        .map(|key| snapshot.find_child_by_decl_id(id, key))
        .collect()
}

fn argument_tree(method: &Method, index: usize, decl_id: &str) -> NodeTree {
    let argument = method.args.get(index);
    let label = if method.args.len() > 1 {
        format!("Argument {}", index + 1)
    } else {
        "Value".into()
    };
    let value = argument.map_or(ParamValue::Trigger(), |arg| {
        if method.readable {
            arg.initial.clone().unwrap_or_else(|| arg.default_value())
        } else {
            arg.default_value()
        }
    });
    let mut param = property(&label, decl_id, value, !method.writable);
    if let Some(arg) = argument {
        param.constraints = constraints(arg);
    }
    if matches!(param.value, ParamValue::Trigger()) {
        param.event_behaviour = ParameterEventBehaviour::Append;
    }
    NodeTree::new(param)
}

fn constraints(argument: &Argument) -> ParameterConstraints {
    ParameterConstraints {
        range: argument.range.clone(),
        ..ParameterConstraints::default()
    }
}

fn trigger(label: &str, decl_id: &str, description: &str) -> NodeTree {
    let mut param = property(label, decl_id, ParamValue::Trigger(), false);
    param.event_behaviour = ParameterEventBehaviour::Append;
    param.node_data_mut().meta.description = Some(description.into());
    NodeTree::new(param)
}

fn property(label: &str, decl_id: &str, value: ParamValue, read_only: bool) -> Parameter {
    let mut param = Parameter::new(label, value, ParameterChangeCheck::ValueChange);
    param.node_data_mut().meta.decl_id = DeclId(decl_id.into());
    param.read_only = read_only;
    param.control_modes_enabled = !read_only && decl_id.starts_with(ARGUMENT);
    param
}

pub(super) fn message(
    snapshot: &ProcessTreeSnapshot,
    path: &str,
    method: &Method,
    nodes: &[NodeId],
    changed: Option<(NodeId, &ParamValue)>,
) -> Option<Outgoing> {
    let mut values = Vec::with_capacity(nodes.len());
    let mut size = 0;
    for node in nodes.iter().take(method.args.len()) {
        let value = if let Some((_, value)) = changed.filter(|(changed, _)| changed == node) {
            value
        } else {
            snapshot.node(*node)?.param_value.as_ref()?
        };
        size += value_weight(value) + 32;
        if size > 60 * 1024 {
            return None;
        }
        values.push(value.clone());
    }
    method.message(path, &values)
}
