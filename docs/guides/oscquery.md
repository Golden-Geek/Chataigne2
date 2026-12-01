# OSCQuery

Add **OSCQuery** from the Modules panel under **Network**. In **Connection**, select a server
discovered on the local network or switch **Server Source** to **Manual** and enter its HTTP
host and port.

OSCQuery reads the separate WebSocket and OSC destinations from the server's `HOST_INFO`.
When an address or port is omitted there, it uses the HTTP address or port. Enter a WebSocket
or OSC host, a nonzero port, or a WebSocket path to override the advertised settings.
**OSC Transport** can use the advertised protocol or explicitly select UDP or TCP.
TCP uses the OSC 1.0 packet length prefix.

Under **Values → Remote**, each OSC address is a Golden node. Use the Inspector to read or
edit its typed value. Methods with multiple arguments expose a parameter for each argument.
Missing addresses are inferred from the tree. Advertised namespace prefixes are preserved,
and server-name wrappers are ignored when the methods advertise addresses at the OSC root.
OSCQuery uses the server's ACCESS flags to choose which values can be edited. The **Listen**
setting can inherit from its container, listen, or ignore. **Listen by Default** sets the
inherited policy at the top of the tree. A container setting subscribes to the methods
under it, with their individual overrides applied. Servers without WebSocket streaming
use periodic HTTP updates for listened values that are readable.

Use **Exclude Branch** in a container's Inspector to remove it and its descendants from
**Values**. This also ends their subscriptions. To restore the branch from the server,
select it under **Parameters → Excluded Branches** and trigger **Sync Branch**.
The project saves exclusions and Listen settings on mirrored nodes.

**Parameters → On Connection** chooses whether Chataigne reads remote values or sends
matching, previously mirrored local writable values at startup and after reconnect.
New methods use the values the server provides. Reconnect also restores active subscriptions.
Use **Refresh Namespace** in Command Tester to reload the address space on demand.

Chataigne owns the client, the imported tree, and its policies. Golden Core provides the
ordinary nodes, Inspector, persistence, and worker wake that the module uses.
