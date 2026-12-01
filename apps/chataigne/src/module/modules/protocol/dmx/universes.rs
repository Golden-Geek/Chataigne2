use super::{DMX_SLOT_COUNT, DmxModule, DmxProtocol, frame::SACN_MAX_UNIVERSE};
use golden_core::{
    edit::{Edit, NodeTree},
    node::{DeclId, Folder, Node, NodeHandle, NodeId, NodeMetaPatch, NodeUserPermissions, UserItemCreationContext},
    parameter::{ParamValue, Parameter, ParameterChangeCheck, ParameterEventBehaviour, RangeConstraint},
    process_ctx::{ProcessCtx, ProcessTreeSnapshot},
};
use std::collections::BTreeSet;

pub(super) const MAX_UNIVERSES: usize = 32;
pub(super) const DEFAULT_UNIVERSE: u16 = 1;
pub(super) const UNIVERSE_ITEM_KIND: &str = "int";

pub(super) fn universe_number(number: u16) -> Parameter {
    let mut param = integer("Universe", i32::from(number), 1.0, f64::from(SACN_MAX_UNIVERSE));
    crate::app::module::enable_module_authoring(param.node_data_mut());
    param
}

pub(super) fn allocate_universe(list: &impl Node, context: &UserItemCreationContext<'_>) -> Option<NodeTree> {
    let mut count = 0;
    let mut used = BTreeSet::new();
    let mut record = |node: &dyn Node| {
        count += 1;
        if let Some(param) = node.as_any().downcast_ref::<Parameter>() {
            if let ParamValue::Int(number) = param.value {
                if let Ok(number) = u16::try_from(number) {
                    used.insert(number);
                }
            }
        }
    };
    let mut child = list.node_data().first_child;
    while let Some(node) = child.and_then(|id| context.node(id)) {
        record(node);
        child = node.node_data().next_sibling;
    }
    context.visit_prepared_children(list.id(), &mut record);
    if count >= MAX_UNIVERSES {
        return None;
    }
    let number = (1..=SACN_MAX_UNIVERSE).find(|number| !used.contains(number))?;
    Some(NodeTree::new(universe_number(number)))
}

pub(super) fn list_id(snapshot: &ProcessTreeSnapshot, module: NodeId) -> Option<NodeId> {
    let parameters = snapshot.find_child_by_decl_id(module, "parameters")?;
    snapshot.find_child_by_decl_id(parameters, "universes")
}

pub(super) fn network_universes(
    snapshot: &ProcessTreeSnapshot,
    module: NodeId,
    limit: u16,
) -> Result<Vec<u16>, String> {
    let list = list_id(snapshot, module).ok_or("DMX universe list is unavailable")?;
    let rows = snapshot.child_ids_slice(list);
    if rows.len() > MAX_UNIVERSES {
        return Err(format!("DMX supports up to {MAX_UNIVERSES} universes per module"));
    }
    let mut used = BTreeSet::new();
    let mut universes = Vec::with_capacity(rows.len());
    for &row in rows {
        let Some(ParamValue::Int(number)) = snapshot.node(row).and_then(|row| row.param_value.as_ref()) else {
            return Err("DMX universe must be an integer".into());
        };
        let number = u16::try_from(*number)
            .ok()
            .filter(|number| (1..=limit).contains(number))
            .ok_or_else(|| format!("DMX universe {number} is outside 1..={limit}"))?;
        if !used.insert(number) {
            return Err(format!("DMX universe {number} is listed more than once"));
        }
        universes.push(number);
    }
    Ok(universes)
}

pub(super) fn group_id(snapshot: &ProcessTreeSnapshot, module: NodeId, universe: u16) -> Option<NodeId> {
    let values = snapshot.find_child_by_decl_id(module, "values")?;
    snapshot.find_child_by_decl_id(values, &format!("universe_{universe}"))
}

fn number_from_group(decl_id: &str) -> Option<u16> {
    decl_id.rsplit('/').next()?.strip_prefix("universe_")?.parse().ok()
}

pub(super) fn channel_address(snapshot: &ProcessTreeSnapshot, module: NodeId, id: NodeId) -> Option<(u16, u16)> {
    let param = snapshot.node(id)?;
    let channel = param
        .decl_id
        .rsplit('/')
        .next()?
        .strip_prefix("channel_")?
        .parse::<u16>()
        .ok()?;
    if !(1..=DMX_SLOT_COUNT as u16).contains(&channel) {
        return None;
    }
    let group = snapshot.node(param.parent?)?;
    let universe = number_from_group(&group.decl_id)?;
    let values = snapshot.node(group.parent?)?;
    (values.decl_id == "values" && values.parent == Some(module)).then_some((universe, channel))
}

pub(super) fn read_levels(snapshot: &ProcessTreeSnapshot, group: NodeId) -> Option<Vec<u8>> {
    let channels = snapshot.child_ids_slice(group);
    if channels.len() != DMX_SLOT_COUNT {
        return None;
    }
    channels
        .iter()
        .map(|&id| match snapshot.node(id)?.param_value.as_ref()? {
            ParamValue::Int(level) => u8::try_from(*level).ok(),
            _ => None,
        })
        .collect()
}

pub(super) fn project_levels(
    ctx: &mut ProcessCtx,
    snapshot: &ProcessTreeSnapshot,
    module: NodeId,
    group: NodeId,
    slots: &[u8],
) {
    for (index, &id) in snapshot.child_ids_slice(group).iter().enumerate() {
        let value = ParamValue::Int(i32::from(slots.get(index).copied().unwrap_or_default()));
        if snapshot.node(id).and_then(|node| node.param_value.as_ref()) != Some(&value) {
            ctx.set_param_from(module, id, value, ParameterEventBehaviour::Coalesce);
        }
    }
}

impl DmxModule {
    pub(super) fn mark_universes_dirty(&mut self) {
        self.universes_dirty = true;
        self.request_service();
    }

    pub(super) fn on_universe_structure_changed(&mut self, ctx: &ProcessCtx, parent: NodeId, _child: NodeId) {
        if ctx
            .tree_snapshot()
            .is_some_and(|snapshot| list_id(snapshot, self.id()) == Some(parent))
        {
            self.mark_universes_dirty();
        }
    }

    pub(super) fn reconcile_universes(&mut self, ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot) {
        let Some(values) = snapshot.find_child_by_decl_id(self.id(), "values") else {
            return;
        };
        let Some(list) = list_id(snapshot, self.id()) else {
            return;
        };
        let declarations = snapshot.child_ids_slice(list);
        if declarations.len() > MAX_UNIVERSES {
            return;
        }
        let usb = self.protocol() == DmxProtocol::Usb;
        let mut desired: BTreeSet<_> = declarations
            .iter()
            .filter_map(|&id| match snapshot.node(id)?.param_value.as_ref()? {
                ParamValue::Int(value) => u16::try_from(*value).ok(),
                _ => None,
            })
            .filter(|&value| (1..=SACN_MAX_UNIVERSE).contains(&value))
            .collect();
        let usb_active = usb || group_id(snapshot, self.id(), DEFAULT_UNIVERSE).is_some();
        if usb_active {
            desired.insert(DEFAULT_UNIVERSE);
        }
        for &id in snapshot.child_ids_slice(values) {
            let Some(node) = snapshot.node(id) else { continue };
            let Some(universe) = number_from_group(&node.decl_id) else {
                continue;
            };
            if desired.remove(&universe) {
                let declared = declarations.iter().any(|&id| {
                    snapshot.node(id).and_then(|row| row.param_value.as_ref())
                        == Some(&ParamValue::Int(i32::from(universe)))
                });
                let visible = if usb { universe == DEFAULT_UNIVERSE } else { declared };
                set_visible(ctx, snapshot, id, visible);
            } else {
                ctx.edits.push(Edit::RemoveNode { node: id });
            }
        }
        let previous = snapshot.child_ids_slice(values).last().copied().filter(|id| {
            snapshot
                .node(*id)
                .is_some_and(|node| number_from_group(&node.decl_id).is_none())
        });
        for universe in desired.into_iter().rev() {
            let tree = channel_group(universe, !usb || universe == DEFAULT_UNIVERSE);
            ctx.edits.push(Edit::AddNodeTree {
                tree,
                parent: values,
                prev_sibling: previous,
            });
        }
    }
}

pub(super) fn set_visible(ctx: &mut ProcessCtx, snapshot: &ProcessTreeSnapshot, id: NodeId, show: bool) {
    let Some(node) = snapshot.node(id) else { return };
    if node.presentation.show_in_inspector_content != show {
        let mut presentation = node.presentation.clone();
        presentation.show_in_inspector_content = show;
        NodeHandle::new(id).patch_meta(
            ctx,
            NodeMetaPatch {
                presentation: Some(presentation),
                ..Default::default()
            },
        );
    }
}

fn channel_group(universe: u16, show: bool) -> NodeTree {
    let mut group = Folder::new(format!("Universe {universe}"));
    let meta = &mut group.node_data_mut().meta;
    meta.decl_id = DeclId(format!("universe_{universe}"));
    meta.user_permissions = NodeUserPermissions::none();
    meta.presentation.collapsed = true;
    meta.presentation.show_in_inspector_content = show;
    let mut tree = NodeTree::new(group);
    tree.children.reserve_exact(DMX_SLOT_COUNT);
    for channel in 1..=DMX_SLOT_COUNT {
        let mut param = integer(&format!("Channel {channel}"), 0, 0.0, 255.0);
        param.node_data_mut().meta.decl_id = DeclId(format!("channel_{channel}"));
        tree.push_child(NodeTree::new(param));
    }
    tree
}

fn integer(label: &str, value: i32, min: f64, max: f64) -> Parameter {
    let mut parameter = Parameter::new(label, ParamValue::Int(value), ParameterChangeCheck::ValueChange);
    parameter.constraints.range = RangeConstraint::uniform(Some(min), Some(max));
    parameter
}
