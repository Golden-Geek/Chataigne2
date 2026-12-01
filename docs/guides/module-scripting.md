# Module Scripting

Module script callbacks are app-owned Chataigne2 behavior. The generic runtime in `golden_core`
only dispatches named callbacks from custom event payloads; callback names, argument shapes, and
module send methods live with the module family that owns them.

Default module script source comes from `src/module/script_templates/`. Each concrete module gets
its own template file, such as `midi_module.js`, `mqtt_module.js`, `osc_module.js`,
`serial_module.js`, or `websocket_server_module.js`, and those files compose shared snippets with
`{{include:...}}`.
Reusable JS documentation snippets in `src/module/script_templates/snippets/` are comment-only
quick references for the functions available on `local`, the module host proxy.

## Runtime Containment

Every script load, reload, export, lifecycle callback, and teardown runs with a monotonic deadline,
an interrupt target, and external cancellation support. The default callback allowance is 50 ms and
200,000 interrupt checks; loads receive 250 ms and 1,000,000 checks. Each runtime is also limited to
16 MiB of memory, a 512 KiB stack, and 1,024 host calls per callback. These are configurable safety
allowances, not realtime scheduling guarantees.

The current host is synchronous. Scripts that leave queued Promise jobs are rejected instead of
silently running asynchronous work outside an invocation budget. Native host functions exposed to
scripts must remain nonblocking; blocking device or network work belongs behind the owning runtime's
bounded command queue.

Host-visible logs, custom events, listener changes, property writes, and method calls are staged for
the invocation. They are admitted in order only after JavaScript and manifest validation succeed.
An exception, cancellation, or budget violation discards the staged operations. This prevents
uncommitted effects from escaping but cannot roll back physical I/O after an admitted host command.

A failed context is quarantined because its JavaScript heap may be partially mutated. The script
node reports a diagnostic and requests a clean runtime on a later tick; unrelated edits, project
serialization, and engine work continue. Inline sources persist as `{ "kind": "inline", "text":
"..." }`, and file sources as `{ "kind": "projectFile", "path": "..." }`. This repairs the prior
internally tagged newtype declaration, which could not serialize a script source, so there is no
successfully encoded prior representation requiring migration.

## Common Callbacks

All scriptable modules expose parameter-change callbacks for their standard module folders:

- `moduleConnectionChanged(param, newValue, oldValue, change)`
- `moduleModuleParameterChanged(param, newValue, oldValue, change)`
- `moduleModuleValueChanged(param, newValue, oldValue, change)`

`param` is the changed parameter node handle. `change` contains the parameter path plus serialized
new and old values.

## Protocol Callbacks

MIDI modules emit:

- `midiMessageReceived(message)`
- `noteOnReceived(channel, note, velocity)`
- `noteOffReceived(channel, note, velocity)`
- `ccReceived(channel, controller, value)`
- `sysExReceived(bytes)`

OSC modules emit:

- `messageReceived(address, payload, message)`

MQTT modules emit:

- `messageReceived(topic, payload, message)`

Gamepad modules emit:

- `gamepadConnected(gamepad)`
- `gamepadDisconnected(gamepad)`
- `gamepadAxisChanged(axis, value, rawValue, gamepad)`
- `gamepadButtonPressed(button, value, gamepad)`
- `gamepadButtonReleased(button, value, gamepad)`
- `gamepadButtonChanged(button, value, pressed, gamepad)`

Streaming modules emit:

- `textReceived(text, source)`
- `dataReceived(bytes, source)`
- `dataReceive(bytes, source)`

Server-style stream modules also emit:

- `clientConnected(clientId, info)`
- `clientDisconnected(clientId, reason)`

`source` is `null` for single-peer transports and a client id for server transports.

## Send Methods

MIDI modules expose:

- `sendNoteOn(channel, note, velocity)`
- `sendNoteOff(channel, note, velocity)`
- `sendFullNote(channel, note, velocity, durationMs, offVelocity)`
- `sendCC(channel, controller, value)`
- `sendControlChange(channel, controller, value)`
- `sendProgramChange(channel, program)`
- `sendPitchBend(channel, value)`
- `sendChannelPressure(channel, pressure)`
- `sendPolyPressure(channel, note, pressure)`
- `sendSysEx(...bytes)`
- `sendSysex(...bytes)`
- `sendRawBytes(...bytes)`

OSC modules expose `sendMessage(address, ...values)`, `sendOSC(address, ...values)`, and
`sendOsc(address, ...values)`.

OSCQuery modules expose:

- `refresh()` reloads the remote address space.
- `setListening(address, enabled)` sets the address's Listen override.
- `setBranchSynced(address, enabled)` excludes or restores a remote container.

Edits to writable mirrored parameters send OSC. Mirrored values use the common module
value callback. See the [OSCQuery guide](oscquery.md) for connection and tree settings.

MQTT modules expose `publish(topic, payload, qos, retain)`, `publishText(topic, text, qos, retain)`,
and `publishJson(topic, value, qos, retain)`.

Streaming modules expose:

- `sendText(text, lineEnding)`
- `sendString(text, lineEnding)`
- `sendBytes(...bytes)`
- `sendData(...bytes)`
- `sendHex(hex)`
- `sendHexString(hex)`

App Control modules expose:

- `launchWatchedApp(target, arguments, workingDirectory)`
- `launchApp(executablePath, arguments, workingDirectory)`
- `launchCommandLine(commandLine, workingDirectory)`
- `killProcess(target, matchMode, hardKill, watched)`
- `controlWindow(target, action, matchMode, watched, x, y, width, height, alwaysOnTop)`

App Control modules emit:

- `watchFolderChanged(folder, change)`
- `appControlCommandRequested(command, details)`
- `appControlCommandFailed(command, error)`

`change` includes the watched folder path plus created, modified, and removed entry lists.

Sound Card modules expose:

- `playFile(path, playbackId)`
- `stopFile(playbackId)`
- `stopAllFiles()`
- `setMasterVolume(volumeDb)`
- `setChannelVolume(channel, volumeDb)`

`playbackId` is a non-empty lane identifier. A new play on the same lane replaces the
loading or active voice, while other lanes remain independent. `channel` must be a
virtual-output node handle owned by that Sound Card, or the stable UUID of that node.
Volume arguments are in dB from -120 through +24.

Sound Card modules emit:

- `playbackStarted(playbackId, path, info)`
- `playbackFinished(playbackId, info)`
- `playbackStopped(playbackId, reason, info)`
- `playbackFailed(playbackId, path, error)`
- `audioDeviceStatusChanged(direction, status)`
- `audioBackendStatusChanged(backend, status)`

Playback lifecycle callbacks are transient live events. They are delivered once and are
not replayed after a UI reconnect, transport resync, or project reload.

Concrete modules should add script methods and callback constants at their own boundary and delegate
shared parsing or payload construction to app-owned family helpers. Do not add Chataigne2-specific
module scripting callbacks to `golden_core` templates or engine modules.
