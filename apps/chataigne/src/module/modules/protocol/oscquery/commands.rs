use crate::app::module_command::{self, CapturedInvocation};
use golden_core::{
    events::{CustomEvent, Event, EventKind},
    node::{Node, NodeId},
    parameter::ParamValue,
    process_ctx::ProcessCtx,
};

pub(super) const REFRESH: &str = "oscquery_refresh_command";

#[golden_core::node("oscquery_refresh_command", label = "Refresh Namespace")]
pub struct OscQueryRefreshCommand {
    base: crate::app::ModuleCommandBase,
}

impl OscQueryRefreshCommand {
    pub fn create() -> Self {
        Self::new(crate::app::ModuleCommandBase::new())
    }

    fn run(&self, ctx: &mut ProcessCtx, event: Option<CustomEvent>) {
        let Some(snapshot) = ctx.tree_snapshot_arc() else {
            return;
        };
        match CapturedInvocation::capture(&snapshot, self.id(), event, &["oscquery_module"]) {
            Ok(invocation) => ctx.call_node_mutation_without_snapshot(invocation.module, |node, _| {
                node.as_any_mut()
                    .downcast_mut::<crate::app::OscQueryModule>()
                    .ok_or("OSCQuery module is unavailable")?
                    .refresh()
            }),
            Err(error) => {
                golden_core::logerror!(format!("Could not refresh OSCQuery namespace: {error}"));
            }
        }
    }
}

#[golden_core::item("module_command", node = "oscquery_refresh_command", via = base, from_struct)]
impl Node for OscQueryRefreshCommand {
    fn child_event_interest_depth(&self, event: &Event) -> u32 {
        u32::from(matches!(event.kind, EventKind::ParamChanged { .. }))
    }

    fn on_param_change(&mut self, ctx: &mut ProcessCtx, param: NodeId, _old_value: ParamValue) {
        if ctx
            .tree_snapshot()
            .is_some_and(|tree| module_command::module_command_triggered(tree, self.id(), param))
        {
            self.run(ctx, None);
        }
    }

    fn on_custom_event(&mut self, ctx: &mut ProcessCtx, event: CustomEvent) {
        if module_command::is_command_execute_request(&event, self.id()) {
            self.run(ctx, Some(event));
        }
    }

    fn project_create(node_type: &str) -> Option<Self> {
        (node_type == REFRESH).then(Self::create)
    }
}
