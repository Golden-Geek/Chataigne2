use super::*;
use crate::app::module_command::ModuleCommandExecuteEvent;

pub(super) fn prepare(source: RetainedPayload<Source>) -> Result<Prepared, String> {
    if !source.is_live() {
        return Err("DMX source or session retired before preparation; request was not sent".into());
    }
    let operation = match &source.input {
        Input::Command(invocation) => command(invocation)?,
        Input::Script { method, args } => {
            let args = &args[..script_arity(method)];
            match *method {
                "setChannel" => script_set_channel(args)?,
                "setChannels" => script_set_channels(args)?,
                "sendFrame" => script_send_frame(args)?,
                "blackout" => script_blackout(args)?,
                _ => unreachable!(),
            }
        }
        Input::Property(slots) => DmxCommandRequest::SendFrame { slots: slots.clone() },
        Input::Channel { channel, level } => DmxCommandRequest::SetChannel {
            channel: *channel,
            value: *level,
        },
        Input::Priority { value, .. } => {
            return Ok(Prepared {
                source: source.clone(),
                operation: Operation::Priority(*value),
                baseline: None,
            });
        }
    };
    let baseline = if matches!(
        operation,
        DmxCommandRequest::SetChannel { .. } | DmxCommandRequest::SetChannels { .. }
    ) {
        Some(universes::read_levels(&source.snapshot, source.output.0).ok_or("DMX channels are unavailable")?)
    } else {
        None
    };
    Ok(Prepared {
        source,
        operation: Operation::Frame(operation),
        baseline,
    })
}

fn script_arity(method: &str) -> usize {
    match method {
        "setChannel" | "setChannels" => 2,
        "sendFrame" => 1,
        "blackout" => 0,
        _ => unreachable!(),
    }
}

pub(super) fn script_universe(method: &str, values: &[ParamValue]) -> Result<u16, String> {
    let expected = script_arity(method);
    if values.len() == expected {
        return Ok(0);
    }
    if values.len() != expected + 1 {
        return Err(format!(
            "{method} requires {expected} arguments and an optional universe"
        ));
    }
    match &values[expected] {
        ParamValue::Int(value) => universe_number(i64::from(*value)),
        _ => Err("DMX universe must be an integer".into()),
    }
}

pub(super) fn command_universe(invocation: &CapturedInvocation) -> Result<u16, String> {
    let Some(node) = invocation
        .snapshot
        .find_child_by_decl_id(invocation.command, "universe")
    else {
        return Ok(0);
    };
    if let Some(value) = invocation
        .execution
        .as_ref()
        .and_then(|payload| payload.get("param_overrides")?.as_array())
        .and_then(|overrides| {
            overrides
                .iter()
                .rev()
                .find(|value| value.get("param_id").and_then(serde_json::Value::as_u64) == Some(node.0))
        })
    {
        return universe_number(
            value
                .get("value")
                .and_then(|value| value.get("Int"))
                .and_then(serde_json::Value::as_i64)
                .ok_or("DMX universe override must be an integer")?,
        );
    }
    match invocation
        .snapshot
        .node(node)
        .and_then(|node| node.param_value.as_ref())
    {
        Some(ParamValue::Int(value)) => universe_number(i64::from(*value)),
        _ => Err("DMX universe must be an integer".into()),
    }
}

fn universe_number(value: i64) -> Result<u16, String> {
    u16::try_from(value)
        .ok()
        .filter(|number| *number <= frame::SACN_MAX_UNIVERSE)
        .ok_or_else(|| format!("Invalid DMX universe {value}"))
}

fn command(invocation: &CapturedInvocation) -> Result<DmxCommandRequest, String> {
    let execution = invocation
        .execution
        .as_ref()
        .map(|value| {
            serde_json::from_value::<ModuleCommandExecuteEvent>((**value).clone())
                .map_err(|error| format!("Invalid DMX command invocation: {error}"))
        })
        .transpose()?;
    if execution
        .as_ref()
        .is_some_and(|event| event.command_id != invocation.command)
    {
        return Err("DMX invocation targets another command".into());
    }
    // Resolve only consumed fields; never clone a whole snapshot overlay (which
    // would copy an oversized authored value even when an override replaces it).
    let value = |name| {
        let id = invocation.snapshot.find_child_by_decl_id(invocation.command, name)?;
        execution
            .as_ref()
            .and_then(|event| event.param_overrides.iter().rev().find(|entry| entry.param_id == id))
            .map(|entry| &entry.value)
            .or_else(|| invocation.snapshot.node(id)?.param_value.as_ref())
    };
    let node_type = invocation
        .snapshot
        .node(invocation.command)
        .map(|node| node.node_type.as_str());
    use crate::app::module_modules_protocol_dmx_commands::*;
    match node_type {
        Some(DMX_SET_CHANNEL_COMMAND_NODE_TYPE) => {
            script_set_channel(&[integer(value("channel"), "channel")?, integer(value("value"), "value")?])
        }
        Some(DMX_SET_CHANNELS_COMMAND_NODE_TYPE) => script_set_channels(&[
            integer(value("channel"), "channel")?,
            ParamValue::Bytes(bytes_value(value("slots"), "channels")?.to_vec()),
        ]),
        Some(DMX_SEND_FRAME_COMMAND_NODE_TYPE) => Ok(DmxCommandRequest::SendFrame {
            slots: bytes_value(value("slots"), "channels")?.to_vec(),
        }),
        Some(DMX_BLACKOUT_COMMAND_NODE_TYPE) => Ok(DmxCommandRequest::Blackout),
        _ => Err("Unsupported DMX command type".into()),
    }
}
fn integer(value: Option<&ParamValue>, name: &str) -> Result<ParamValue, String> {
    let value = value.ok_or_else(|| format!("Missing DMX {name}"))?;
    if matches!(value, ParamValue::Str(text) | ParamValue::File(text) | ParamValue::Enum(text) if text.len() > 32) {
        return Err(format!("DMX {name} numeric text exceeds 32 bytes"));
    }
    value
        .as_int()
        .map(ParamValue::Int)
        .ok_or_else(|| format!("Invalid DMX {name}"))
}
fn bytes_value<'a>(value: Option<&'a ParamValue>, name: &str) -> Result<&'a [u8], String> {
    match value {
        Some(ParamValue::Bytes(slots)) if slots.len() <= DMX_SLOT_COUNT => Ok(slots),
        _ => Err(format!("DMX {name} requires a byte array of at most 512 slots")),
    }
}
