# Fault Injection (testing only)

> **Testing only. Never enable this on a production instance.** With it on, anyone who can call the API can make an element of a running flow fail. Code is the source of truth: this may have drifted; read the code for the current behaviour.

Fault injection makes a named element of a running flow fail, so a containment check ("one flow fails, the others go on") can be run on a beta or test instance without a special build. The beta image is a release build, so the route is not compiled out; it is switched off by default and refuses every call until it is switched on at startup.

## Switching it on

| Setting | Value |
|---|---|
| Environment | `STROM_DEBUG_FAULT_INJECTION=true` (also `1`, `yes`, `on`) |
| Config file | `[debug]` `fault_injection = true` |

The default is off. It is read once at startup; there is no API to turn it on. While it is off, the route answers `404` with a message that names the setting.

The route is under `/api`, so when authentication is on, it needs the same login or API key as the rest of the API.

## The route

`POST /api/flows/{id}/debug/fault`

```json
{ "element_id": "mixer:compositor", "mode": "error", "message": "injected fault" }
```

- `element_id`: a standalone element id, or `block_id:element` for an element inside a block. A flow's debug info (`GET /api/flows/{id}/debug`) and the debug graph show the names.
- `mode`: see below.
- `message`: optional text of the error.

Answers `200` when the fault was injected, `404` when the flow is not running or has no such element (or fault injection is off), `400` for a flow id that is not a UUID.

## Modes

- `error`: posts an ERROR message on the flow's bus as if the element had posted it. The flow reports a pipeline error event naming the element, as for any element error. It does not stop the element's thread or change its state: whatever contains or does not contain an element error today does the same here.

A mode that stalls an element's pads is not implemented.

## Beta recipe

1. Start the beta instance with `STROM_DEBUG_FAULT_INJECTION=true`.
2. Start two flows, for example two test sources into `fakesink`s (or the flows under check).
3. Note that both flows are `PLAYING` (`GET /api/flows/{id}`) and that buffers flow.
4. Inject the fault into an element of flow A:

   ```sh
   curl -X POST http://localhost:8080/api/flows/$FLOW_A/debug/fault \
     -H 'Content-Type: application/json' \
     -d '{"element_id": "sink", "mode": "error"}'
   ```

5. Flow A reports the error (a `PipelineError` event on the WebSocket, and an error line in the log). Flow B must still be `PLAYING` with buffers flowing.
6. Restart the instance without the setting when done.
