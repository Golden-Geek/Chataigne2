pub(crate) mod compiler;

use golden_core::{
    events::{Event, EventKind},
    item, node,
    node::{
        Node, NodeCreationContext, NodeId, NodeMetaPatch, NodeReference, NodeUserPermissions,
        UserContainerRules, UserCreatableItem,
    },
    parameter::ParamValue,
    process_ctx::{ProcessCtx, ProcessTreeSnapshot},
};

// ─── Shared init for all leaf conditions ─────────────────────────────────────
//
// All leaf conditions share the same `init` body. This macro removes that
// repetition. `project_create`, `project_encode_data`, and other Node
// boilerplate are provided by the `#[item(..., from_struct)]` proc-macro.

macro_rules! leaf_condition_init {
    () => {
        fn init(&mut self, _ctx: &mut ProcessCtx) {
            self.node_data_mut().meta.user_permissions = NodeUserPermissions::all();
        }
    };
}

// ─── InputValueCondition ─────────────────────────────────────────────────────

/// Authored Input Value condition lowered once into the compiled condition IR.
#[node("sm_input_value_condition", label = "Input Value")]
#[children(
    valid: bool = false (
        label = "Valid",
        description = "Current result of this condition after applying its delays and toggle mode.",
        read_only = true,
        show_in_inspector_content = false
    );
    toggle_mode: bool = false (
        label = "Toggle Mode",
        description = "Latch the condition result and flip it whenever the condition produces a true result.",
        show_in_inspector_content = false
    );
    folder(advanced, label = "Advanced", collapsed = true) {
        validation_delay_s: f64 = 0.0 [0.0..] (
            label = "Validation Delay",
            description = "Seconds the condition must stay true before it becomes valid.",
            widget = "time_slider"
        );
        invalidation_delay_s: f64 = 0.0 [0.0..] (
            label = "Invalidation Delay",
            description = "Seconds the condition must stay false before it becomes invalid.",
            widget = "time_slider"
        );
    }
    source: NodeReference (
        label = "Source",
        description = "Parameter whose value this condition evaluates.",
        reference_target_kind = golden_core::parameter::ReferenceTargetKind::ParameterOnly,
        reference_allow_projections = true
    );
    source_projection: golden_core::parameter::Enum = "none" (
        label = "Projection",
        description = "Component of a vector or color to compare. None uses the full value.",
        show_in_inspector_content = false,
        enum_options = ["none", "x", "y", "z", "r", "g", "b", "a"]
    );
    comparator: golden_core::parameter::Enum = "equal" (
        label = "Comparator",
        description = "Comparison used to decide whether the condition is valid.",
        show_in_inspector_content = false,
        enum_options = [
            "equal",
            "not_equal",
            "greater_than",
            "greater_than_or_equal",
            "less_than",
            "less_than_or_equal",
            "between",
            "outside",
            "contains",
            "does_not_contain",
            "starts_with",
            "ends_with",
            "regex_match",
            "value_changed",
            "magnitude_greater_than",
            "magnitude_less_than",
            "speed_greater_than",
            "speed_less_than",
            "abs_speed_greater_than",
            "abs_speed_less_than",
            "luminance_greater_than",
            "luminance_less_than",
            "alpha_greater_than",
            "alpha_less_than"
        ]
    );
    reference: f64 = 0.0 (
        label = "Reference",
        description = "Numeric value to compare against. Between and Outside use it as the lower endpoint.",
        show_in_inspector_content = false
    );
    reference_max: f64 = 1.0 (
        label = "Reference Max",
        description = "Upper endpoint for Between and Outside comparisons.",
        show_in_inspector_content = false
    );
    reference_bool: bool = true (
        label = "Reference (Boolean)",
        description = "Boolean value to compare against.",
        show_in_inspector_content = false
    );
    reference_string: String = String::new() (
        label = "Reference (String)",
        description = "Text or pattern to compare against, depending on the selected comparison.",
        show_in_inspector_content = false
    );
    reference_vec2: ParamValue = ParamValue::Vec2(0.0, 0.0) (
        label = "Reference (Vec2)",
        description = "Two-dimensional vector to compare against.",
        show_in_inspector_content = false
    );
    reference_vec3: ParamValue = ParamValue::Vec3(0.0, 0.0, 0.0) (
        label = "Reference (Vec3)",
        description = "Three-dimensional vector to compare against.",
        show_in_inspector_content = false
    );
    reference_color: ParamValue = ParamValue::Color(0.0, 0.0, 0.0, 1.0) (
        label = "Reference (Color)",
        description = "Color to compare against.",
        show_in_inspector_content = false
    );
)]
pub struct InputValueCondition {}

#[item("sm_condition", node = "sm_input_value_condition", from_struct)]
impl Node for InputValueCondition {
    leaf_condition_init!();
}

// ─── InputNodeCondition ──────────────────────────────────────────────────────

/// Authored Input Node condition lowered once into the compiled condition IR.
#[node("sm_input_node_condition", label = "Input Node")]
#[children(
    toggle_mode: bool = false (
        label = "Toggle Mode",
        description = "Latch the condition result and flip it whenever the condition produces a true result."
    );
    validation_delay_s: f64 = 0.0 (
        label = "Validation Delay (s)",
        description = "Seconds the condition must stay true before it becomes valid."
    );
    invalidation_delay_s: f64 = 0.0 (
        label = "Invalidation Delay (s)",
        description = "Seconds the condition must stay false before it becomes invalid."
    );
    provider_node: NodeReference (
        label = "Node",
        description = "Node that provides the value evaluated by this condition."
    );
    endpoint_id: String = String::new() (
        label = "Endpoint",
        description = "Value endpoint to read from the selected node."
    );
    comparator: golden_core::parameter::Enum = "equal" (
        label = "Comparator",
        description = "Comparison used to decide whether the condition is valid.",
        enum_options = [
            "equal",
            "not_equal",
            "greater_than",
            "greater_than_or_equal",
            "less_than",
            "less_than_or_equal",
            "between",
            "outside",
            "is_true",
            "is_false",
            "contains",
            "does_not_contain",
            "starts_with",
            "ends_with",
            "regex_match",
            "value_changed",
            "magnitude_greater_than",
            "magnitude_less_than",
            "speed_greater_than",
            "speed_less_than",
            "abs_speed_greater_than",
            "abs_speed_less_than",
            "luminance_greater_than",
            "luminance_less_than",
            "alpha_greater_than",
            "alpha_less_than"
        ]
    );
    reference: f64 = 0.0 (
        label = "Reference",
        description = "Numeric value to compare against. Between and Outside use it as the lower endpoint."
    );
    reference_max: f64 = 1.0 (
        label = "Reference Max",
        description = "Upper endpoint for Between and Outside comparisons."
    );
    reference_string: String = String::new() (
        label = "Reference (String)",
        description = "Text or pattern to compare against, depending on the selected comparison.",
        show_in_inspector_content = false
    );
    reference_bool: bool = true (
        label = "Reference (Boolean)",
        description = "Boolean value to compare against.",
        show_in_inspector_content = false
    );
    reference_vec2: ParamValue = ParamValue::Vec2(0.0, 0.0) (
        label = "Reference (Vec2)",
        description = "Two-dimensional vector to compare against.",
        show_in_inspector_content = false
    );
    reference_vec3: ParamValue = ParamValue::Vec3(0.0, 0.0, 0.0) (
        label = "Reference (Vec3)",
        description = "Three-dimensional vector to compare against.",
        show_in_inspector_content = false
    );
    reference_color: ParamValue = ParamValue::Color(0.0, 0.0, 0.0, 1.0) (
        label = "Reference (Color)",
        description = "Color to compare against.",
        show_in_inspector_content = false
    );
)]
pub struct InputNodeCondition {}

#[item("sm_condition", node = "sm_input_node_condition", from_struct)]
impl Node for InputNodeCondition {
    leaf_condition_init!();
}

// ─── ScriptCondition ─────────────────────────────────────────────────────────

/// Authored Script condition lowered into the compiled condition IR and
/// evaluated through the condition runtime's script-host contract.
#[node("sm_script_condition", label = "Script")]
#[children(
    toggle_mode: bool = false (
        label = "Toggle Mode",
        description = "Latch the condition result and flip it whenever the condition produces a true result."
    );
    validation_delay_s: f64 = 0.0 (
        label = "Validation Delay (s)",
        description = "Seconds the condition must stay true before it becomes valid."
    );
    invalidation_delay_s: f64 = 0.0 (
        label = "Invalidation Delay (s)",
        description = "Seconds the condition must stay false before it becomes invalid."
    );
    script: String = String::new() (
        label = "Script",
        description = "Script that determines whether this condition is valid.",
        show_in_inspector_content = false
    );
)]
pub struct ScriptCondition {}

#[item("sm_condition", node = "sm_script_condition", from_struct)]
impl Node for ScriptCondition {
    leaf_condition_init!();
}

// ─── ConditionGroup ──────────────────────────────────────────────────────────

/// Authored condition group lowered once into the compiled condition IR.
#[node("sm_condition_group", label = "Condition Group")]
#[children(
    toggle_mode: bool = false (
        label = "Toggle Mode",
        description = "Latch the condition result and flip it whenever the condition produces a true result."
    );
    operator: golden_core::parameter::Enum = "all" (
        label = "Operator",
        description = "Rule used to combine the validity of the child conditions.",
        show_in_inspector_content = false,
        enum_options = ["all", "any", "none", "at_least", "exactly"]
    );
    operator_count: f64 = 1.0 (
        label = "Count",
        description = "Number of valid child conditions required by At Least or Exactly.",
        show_in_inspector_content = false
    );
    validation_delay_s: f64 = 0.0 (
        label = "Validation Delay (s)",
        description = "Seconds the condition must stay true before it becomes valid."
    );
    invalidation_delay_s: f64 = 0.0 (
        label = "Invalidation Delay (s)",
        description = "Seconds the condition must stay false before it becomes invalid."
    );
)]
pub struct ConditionGroup {}

#[item("sm_condition", node = "sm_condition_group", from_struct)]
impl Node for ConditionGroup {
    fn on_node_ready(&mut self, ctx: &mut ProcessCtx, _context: NodeCreationContext) {
        sync_condition_operator_visibility(ctx, self.id());
    }

    fn child_event_interest_depth(&self, event: &Event) -> u32 {
        match event.kind {
            EventKind::ChildAdded { .. } | EventKind::ChildRemoved { .. } => u32::MAX,
            _ => 0,
        }
    }

    fn on_child_added(&mut self, ctx: &mut ProcessCtx, parent: NodeId, _child: NodeId) {
        if parent == self.id() {
            sync_condition_operator_visibility_after_child_added(ctx, self.id(), _child);
        }
    }

    fn on_child_removed(&mut self, ctx: &mut ProcessCtx, parent: NodeId, _child: NodeId) {
        if parent == self.id() {
            sync_condition_operator_visibility_after_child_removed(ctx, self.id(), _child);
        }
    }

    fn user_container_rules(&self) -> Option<UserContainerRules> {
        Some(UserContainerRules::new(&["sm_condition"]))
    }

    fn user_container_accepts_item(&self, item_type: &str, item_kind: &str) -> bool {
        item_kind == "sm_condition"
            && crate::app::declared_user_item_type_matches(item_type, "sm_condition")
    }

    fn user_creatable_items(&self) -> Vec<UserCreatableItem> {
        ordered_condition_creatable_items()
    }

    fn create_user_item(&self, node_type: &str) -> Option<Box<dyn Node>> {
        crate::app::create_declared_user_item(node_type, "sm_condition")
    }

    fn init(&mut self, _ctx: &mut ProcessCtx) {
        self.node_data_mut().meta.user_permissions = NodeUserPermissions::all();
    }
}

/// Authored Add-menu order for `sm_condition` items. The leaf conditions come
/// first; the Condition Group wrapper is rendered last, below a divider.
const CONDITION_ITEM_ORDER: &[&str] = &[
    "sm_input_value_condition",
    "sm_input_node_condition",
    "sm_script_condition",
    "sm_condition_group",
];

/// Returns the declared `sm_condition` creatable items in authored Add-menu
/// order, with a separator rendered above the Condition Group wrapper.
///
/// The codegen catalog emits items sorted alphabetically by Rust type name;
/// this reorders them to the product-authored sequence in the app layer so the
/// shared codegen stays policy-free.
pub(crate) fn ordered_condition_creatable_items() -> Vec<UserCreatableItem> {
    let mut items = crate::app::declared_user_creatable_items("sm_condition");
    items.sort_by_key(|item| {
        CONDITION_ITEM_ORDER
            .iter()
            .position(|node_type| *node_type == item.node_type)
            .unwrap_or(usize::MAX)
    });
    items
        .into_iter()
        .map(|item| {
            let separator_before = item.node_type == "sm_condition_group";
            item.with_select_when_created(false)
                .with_separator_before(separator_before)
        })
        .collect()
}

pub(crate) fn sync_condition_operator_visibility(ctx: &mut ProcessCtx, group: NodeId) {
    sync_condition_operator_visibility_with_change(ctx, group, ConditionChildChange::None);
}

pub(crate) fn sync_condition_operator_visibility_after_child_added(
    ctx: &mut ProcessCtx,
    group: NodeId,
    child: NodeId,
) {
    sync_condition_operator_visibility_with_change(ctx, group, ConditionChildChange::Added(child));
}

pub(crate) fn sync_condition_operator_visibility_after_child_removed(
    ctx: &mut ProcessCtx,
    group: NodeId,
    child: NodeId,
) {
    sync_condition_operator_visibility_with_change(ctx, group, ConditionChildChange::Removed(child));
}

fn sync_condition_operator_visibility_with_change(
    ctx: &mut ProcessCtx,
    group: NodeId,
    change: ConditionChildChange,
) {
    let Some(snapshot_arc) = ctx.tree_snapshot_arc() else {
        return;
    };
    let snapshot = snapshot_arc.as_ref();
    let visible = condition_item_count_after_change(snapshot, group, change) >= 2;
    let Some(operator_id) = snapshot.find_child_by_decl_id(group, "operator") else {
        return;
    };
    let Some(operator) = snapshot.node(operator_id) else {
        return;
    };
    if operator.presentation.show_in_inspector_content == visible {
        return;
    }

    let mut presentation = operator.presentation.clone();
    presentation.show_in_inspector_content = visible;
    ctx.patch_node_meta(
        operator_id,
        NodeMetaPatch {
            presentation: Some(presentation),
            ..NodeMetaPatch::default()
        },
    );
}

#[derive(Clone, Copy)]
enum ConditionChildChange {
    None,
    Added(NodeId),
    Removed(NodeId),
}

fn condition_item_count_after_change(
    snapshot: &ProcessTreeSnapshot,
    group: NodeId,
    change: ConditionChildChange,
) -> usize {
    let child_ids = snapshot.child_ids(group);
    let count = child_ids
        .iter()
        .filter(|child| condition_item_in_snapshot(snapshot, **child))
        .count()
        as isize;
    let adjusted = match change {
        ConditionChildChange::None => count,
        ConditionChildChange::Added(child) if !child_ids.contains(&child) => count + 1,
        ConditionChildChange::Removed(child)
            if child_ids.contains(&child) && condition_item_in_snapshot(snapshot, child) =>
        {
            count - 1
        }
        _ => count,
    };
    adjusted.max(0) as usize
}

fn condition_item_in_snapshot(snapshot: &ProcessTreeSnapshot, child: NodeId) -> bool {
    snapshot
        .node(child)
        .is_some_and(|node| node.param_value.is_none())
}

#[cfg(test)]
mod tests;
