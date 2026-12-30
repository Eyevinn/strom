# Audio Mixer — Operator Guide

> **Code is the source of truth** — this may have drifted; read the code for the current
> implementation, and check the in-app UI.

A reference to the internal routing, signal flow and tap points of the
strom **Audio Mixer** block. Written for audio engineers and mixer
operators — no software internals, just signal flow.

The mixer behaves like a small digital console (Behringer X32 / Yamaha
TF family). If you know one of those, the layout will feel familiar.

---

## 1. At a glance

```mermaid
flowchart LR
    classDef input  fill:#1b3a4b,stroke:#7fb3d5,color:#fff
    classDef bus    fill:#3b2a4e,stroke:#b39ddb,color:#fff
    classDef out    fill:#1e4d2b,stroke:#a5d6a7,color:#fff
    classDef solo   fill:#5c2b29,stroke:#ef9a9a,color:#fff

    IN["Channel<br/>Inputs<br/>1 … N"]:::input
    CH["Channel Strip<br/>Gain · HPF · Gate · Comp ·<br/>EQ · Pan · Fader · Mute"]:::input
    GRP["Group Buses<br/>1 … 32"]:::bus
    AUX["Aux Buses<br/>1 … 32<br/>(pre/post)"]:::bus
    MAIN["Main Bus<br/>Comp · EQ · Master Fader ·<br/>Limiter"]:::bus
    SOLO["Solo Bus<br/>(PFL + AFL)"]:::solo
    MON["Monitor Bus<br/>auto: Main ⇄ Solo"]:::bus
    MAIN_OUT["Main Out"]:::out
    GRP_OUT["Group Outs"]:::out
    AUX_OUT["Aux Outs"]:::out
    MON_OUT["Monitor Out"]:::out

    IN --> CH
    CH --> GRP
    CH --> MAIN
    CH --> AUX
    CH -. PFL/AFL .-> SOLO
    GRP --> MAIN
    MAIN --> MAIN_OUT
    GRP --> GRP_OUT
    AUX --> AUX_OUT
    MAIN --> MON
    SOLO --> MON
    MON --> MON_OUT
```

| Input/output | Count | Notes |
|---|---|---|
| Channel inputs | 1 – 128 (default 8) | Stereo. Set at construction time. |
| Aux buses | 0 – 32 (default 0) | Stereo. Each send is pre- or post-fader (per channel × bus). |
| Groups (subgroups) | 0 – 32 (default 0) | Stereo. Each group has its own output **and** also feeds Main. |
| Main output | 1 | Stereo. |
| Monitor output | 1 | Stereo. Follows Main, switches to Solo bus on PFL/AFL. |
| Direct outputs | one per channel, off by default | Stereo. Turned on by the `direct_outs` setting. See [3.1](#31-direct-outputs). |

The mixer runs at one sample rate, set by the **Sample Rate** property (default 48 kHz,
construction-time). Every input is resampled to it, so inputs at different rates can be
mixed, and every output (main, monitor, aux, group) runs at it.

---

## 2. Channel strip

Each channel is identical and is processed in this order:

```
                ┌─────────────────────────────────────────────────┐
                │                                                 │
INPUT  ──►  GAIN ──► HPF ──► GATE ──► COMP ──► EQ ──► METER ──► [TAP A] ──► PAN ──► FADER ──► [TAP B] ──►  ROUTING
              (dB)    (Hz)                                         │                  + MUTE         │              │
                                                                  │                                  │              ├──► Main
                                                                  │                                  │              ├──► Group 1…N
                                                                  │                                  │              └──► (aux sends, see below)
                                                                  │                                  │
                                                                  │   ┌──────────────────────────────┘
                                                                  ▼   ▼
                                                               [Pre-fader tap]   [Post-fader tap]
                                                                  │   │
                                                                  │   ├──► PFL (Pre-Fader Listen)
                                                                  │   └──► AFL (After-Fader Listen)
                                                                  │
                                                                  └──► Pre-fader aux sends
                                                                       (Post-fader aux sends take from [TAP B])
```

The channel **METER** is tapped pre-fader (right after EQ, before pan /
fader / mute). It shows the signal hitting the fader regardless of fader
position or mute — convention is *inputs metered pre-fader, outputs
(buses) metered post-master*. Use PFL/AFL when you want to listen to
the pre- or post-fader signal.

### Stages

| # | Stage | Range / type | Notes |
|---|---|---|---|
| 1 | **Input Gain** | −20 dB … +20 dB | Trim. Sets working level into the channel processing. |
| 2 | **HPF** | 20 Hz … 500 Hz, 24 dB/oct | Bypass when disabled. Default cutoff 80 Hz. |
| 3 | **Gate** | Threshold −60 … 0 dB, Attack 0–200 ms, Release 10–1000 ms | Stereo gate. Defaults: −40 dB / 5 ms / 100 ms. |
| 4 | **Compressor** | Thresh −60…0 dB · Ratio 1:1…20:1 · Atk 0–200 ms · Rel 10–1000 ms · Makeup 0…+24 dB · Knee −24…0 dB | Stereo. Defaults: −20 dB / 4:1 / 10 ms / 100 ms / 0 dB / −6 dB. |
| 5 | **EQ** | 4 bell bands (Low / Low-Mid / Hi-Mid / High), Gain −15 … +15 dB, Q 0.1 … 10 | Default freqs: 80 / 400 / 2000 / 8000 Hz. All bands flat by default. |
| 6 | **Pan** | −1.0 = hard L · 0.0 = centre · +1.0 = hard R | Constant-power panorama. |
| 7 | **Fader** | 0.0 … 2.0 (linear gain, ≈ −∞ dB … +6 dB) | 1.0 = unity. A short 20 ms anti-zipper ramp is applied to fader moves. |
| 8 | **Mute** | On/Off | A 30 ms anti-click ramp is applied automatically on mute toggle. |
| 9 | **Meter (channel)** | RMS + Peak + Decay, 100 ms update | **Pre-fader, post-EQ/dynamics.** Shows the signal hitting the fader — independent of fader position and mute. Use AFL to read the post-fader signal. |

Each processing stage (HPF, Gate, Comp, EQ) has an independent **on/off
enable** — when disabled the audio passes through unaltered, so the
settings are preserved while you compare.

### Tap points

There are two tap points per channel that determine where signals branch off:

| Tap | Location | Used by |
|---|---|---|
| **A — Pre-fader** | After EQ, before Pan/Fader/Mute | • Channel meter<br>• PFL listen<br>• Pre-fader aux sends (monitor / IEM feeds) |
| **B — Post-fader** | After Fader, after Mute | • AFL listen<br>• Post-fader aux sends (FX / headphone sends)<br>• Routing to Main / Groups |

> **Why this matters.** A *pre-fader* feed is **independent** of the
> channel fader and mute — useful for stage monitor mixes where the
> performer's level should not change when the FOH engineer pulls the
> fader. A *post-fader* feed **tracks** the fader and mute — what you
> hear in the room is proportional to what you send to that bus.

---

## 3. Routing — channel to buses

Every channel can be independently routed to **Main**, to any of the
**Groups**, and to any of the **Aux** buses.

```
                                          ┌──────────► MAIN  (on/off)
                                          │
[Channel post-fader] ───► ROUTING TEE ────┼──────────► GROUP 1 (on/off)
                                          ├──────────► GROUP 2 (on/off)
                                          │                ⋮
                                          └──────────► GROUP N (on/off)


[Channel pre-fader]  ──┐
                       ├──► (pre/post selector, per channel × per bus)
[Channel post-fader] ──┘                │
                                        ▼
                                  AUX SEND LEVEL (0.0–2.0)
                                        │
                                        ▼
                                    AUX BUS 1…M
```

- **To Main / To Group N** are **routing switches** (on/off). The bus
  master controls the final level.
- **Aux Sends** have an **individual send level per channel × per bus**
  (0.0 = no send, 2.0 = +6 dB send). Each aux send can independently
  be set to pre-fader or post-fader.
- **All aux sends default to *post-fader***. Set the sends into a bus to
  pre-fader when using it for stage monitors or IEMs. Pre/post is a
  construction-time setting: changing it rebuilds the mixer when the
  flow restarts, it does not switch live.

### 3.1 Direct outputs

With **Direct Outs** on (construction time), each channel gets an output
pad `direct_out_N` carrying exactly what that channel sends to Main:
after its fader, mute and **To Main** switch, before the Main sum and
the Main processing. A mute or To Main change fades on the direct out
with the same ramp as on Main.

```
[Channel post-fader] ──► ROUTING TEE ──► TO MAIN (on/off) ──┬──► MAIN
                                                            └──► DIRECT OUT N
```

This is not the direct out of a hardware console, which taps the
channel at a chosen point (input, pre-EQ, pre-fader, post-fader) and
ignores the channel's bus assignments. Here the To Main switch applies:
a channel routed only to a group reaches program through the group but
is **silent on its direct out**.

If nothing pulls from a direct out, its audio is dropped; Main is not
held up. A consumer that stops and resumes first receives up to 3 s of
old audio.

A direct out carries nothing until its channel has input. (With Force
Live on, the default, the other outputs carry silence instead.) A
consumer that waits for its first audio before starting gets nothing
until a source reaches that channel, and the flow reports itself as
paused instead of playing until then. Main and the other outputs keep
playing. A raw GStreamer sink with `async` left on (for example
`interaudiosink`) waits like this. The Strom outputs do not, including
NDI, DeckLink audio, TAMS and Inter Output.

### Quick routing matrix view

```
                  Main   Grp1   Grp2   …   Aux1(post)  Aux2(post)   Aux3(pre)  …
        Ch 1      [ x ]  [   ]  [ x ]  …    0.85 ───      0.40 ───    1.00 ┄┄┄
        Ch 2      [ x ]  [ x ]  [   ]  …    0.00          0.60 ───    0.50 ┄┄┄
        Ch 3      [   ]  [ x ]  [ x ]  …    1.00 ───      0.00        0.00
         ⋮                                                ┄┄ = pre-fader   ─── = post-fader
```

---

## 4. The buses

### 4.1 Main bus

```
   Channel sends ──►  MAIN MIX  ──►  COMP  ──►  EQ  ──►  MASTER FADER + MUTE  ──►  LIMITER  ──►  METER  ──►  MAIN OUT
   Group   sends ──►
```

| Stage | Range | Default | Notes |
|---|---|---|---|
| **Comp** | Thresh −60…0 · Ratio 1:1…20:1 · Atk 0–200 ms · Rel 10–1000 ms · Makeup 0…+24 dB · Knee −24…0 dB | disabled, same defaults as channel comp | Bus glue compressor. |
| **EQ** | 4 bell bands, Gain ±15 dB, Q 0.1–10 | disabled, flat (80 / 400 / 2000 / 8000 Hz) | Tonal correction of the whole mix. |
| **Master Fader** | 0.0 … 2.0 (≈ −∞ … +6 dB) | 1.0 (unity) | Anti-zipper 20 ms ramp. |
| **Main Mute** | On/Off | Off | 30 ms anti-click ramp on toggle. |
| **Limiter** | Threshold −20 … 0 dB | enabled, −3 dB | Final brick-wall, after the master fader, so a fader above unity cannot push the output past the ceiling. Leave enabled in live use. |
| **Meter (main)** | RMS + Peak + Decay | always on | **Tap is post-master-fader/mute, post-limiter** — true output level. |

### 4.2 Group buses (subgroups)

Groups are stereo subgroups. Each group:

- has its own **master fader and mute**,
- has its own **dedicated meter**,
- has its own **output pad** (e.g. for stems / multitrack),
- **also feeds the Main bus** — so a group acts like a sub-master.

```
              ┌──► GROUP OUT  (stem)
              │
   Channels ─►│  GROUP MIX ──► GROUP FADER + MUTE ──► METER ──┤
              │                                                │
              └────────────────────────────────────────────────┴──► to MAIN
```

### 4.3 Aux buses

Aux buses are stereo. Each aux bus:

- has its own **master fader and mute**,
- has its own **dedicated meter**,
- has its own **output pad** (FX engine, IEM transmitter, recorder, …),
- does **NOT** feed Main.

```
   Channel sends (per-ch level, pre or post) ──►  AUX MIX ──► AUX MASTER + MUTE ──► METER ──► AUX OUT
```

### 4.4 Monitor & Solo bus

The mixer has an intelligent Monitor bus designed for control-room /
headphone monitoring.

```
     ┌─ from EVERY channel ────────────────────────────────┐
     │   PFL tap (pre-fader)  ─► PFL switch ──┐            │
     │   AFL tap (post-fader) ─► AFL switch ──┤            │
     ├─ from EVERY aux and group master ──────┤            │
     │   AFL tap (post-master) ─► AFL switch ─┤            │
     │                                        ▼            │
     │                                   SOLO MIX          │
     └────────────────────────────────────────┬────────────┘
                                              │
                                       [SOLO → MON gate]──┐
                                                          ▼
                              MAIN OUT  ──► [MAIN → MON gate]──► MONITOR MIX ──► MONITOR FADER ──► METER ──► MONITOR OUT
```

**Behaviour:**

- When **nothing** has PFL or AFL active, the Monitor bus is fed by
  the **Main output** — you hear what FOH hears.
- As soon as **any channel** has PFL or AFL engaged, or any aux or group
  bus has AFL engaged, the Monitor bus **automatically switches** to the
  **Solo bus** — you hear only what is soloed.
- Release all PFL/AFL buttons → Monitor returns to Main.

The switchover is fully automatic. The operator only presses **PFL** or
**AFL** on individual channels or buses; the monitor source follows.

| Button | Listens to | Affected by channel fader? |
|---|---|---|
| **PFL** | Channel pre-fader tap | **No** — independent of fader/mute. |
| **AFL** | Channel post-fader tap | **Yes** — tracks fader and mute. |
| **Aux / Group AFL** | Bus post-master tap | **Yes** — tracks the bus master fader and mute. |

Multiple PFL/AFL taps can be active simultaneously — they sum into
the Solo bus.

---

## 5. Metering — tap-point summary

```mermaid
flowchart LR
    classDef metr fill:#5a4a1f,stroke:#ffd54f,color:#fff,stroke-width:2px

    CHIN["Channel in"]
    CHPROC["Gain / HPF / Gate / Comp / EQ"]
    CHFADER["Pan / Fader / Mute"]
    CHM(["Channel<br/>METER"]):::metr
    MAIN["Main: Comp/EQ/Lim/Fader"]
    MAINM(["Main<br/>METER"]):::metr
    GRP["Group fader"]
    GRPM(["Group<br/>METER"]):::metr
    AUX["Aux fader"]
    AUXM(["Aux<br/>METER"]):::metr
    MONFADER["Monitor fader"]
    MONM(["Monitor<br/>METER"]):::metr

    CHIN --> CHPROC --> CHM --> CHFADER --> MAIN
    CHFADER --> GRP --> GRPM
    CHFADER --> AUX --> AUXM
    MAIN --> MAINM
    MAINM --> MONFADER --> MONM
```

| Meter | Where it taps | What it shows |
|---|---|---|
| Channel meter | **Pre-fader, post-EQ/dynamics** | The signal hitting the fader — independent of fader position and mute. Use AFL to listen to the post-fader signal. |
| Group meter | **Post-group-fader/mute** | Group output level. |
| Aux meter | **Post-aux-master/mute** | Aux output level. |
| Main meter | **Post-master-fader/mute, post-limiter** | True main output level. |
| Monitor meter | **Post-monitor-fader** | What's going to the monitor out (Main or Solo). |

All meters update at **100 ms** and report RMS, Peak and Decay.

---

## 6. Defaults reference

### Channel strip defaults

| Parameter | Default |
|---|---|
| Input Gain | 0 dB |
| Pan | 0.0 (centre) |
| Fader | 1.0 (unity, 0 dB) |
| Mute | Off |
| HPF | disabled, 80 Hz |
| Gate | disabled, −40 dB / 5 ms / 100 ms |
| Compressor | disabled, −20 dB / 4:1 / 10 ms / 100 ms / 0 dB makeup / −6 dB knee |
| EQ | disabled, all bands flat (80 / 400 / 2000 / 8000 Hz, Q = 1) |
| PFL / AFL | Off (not saved with the project) |
| Route to Main | **On** |
| Route to Group N | Off |
| Aux send level | 0.0 |
| Aux send pre/post | **post-fader** |

### Bus / global defaults

| Parameter | Default |
|---|---|
| Number of channels | 8 |
| Number of aux buses | 0 |
| Number of groups | 0 |
| Sample rate | 48 kHz |
| Main fader | 1.0 (unity) |
| Main mute | Off |
| Main Compressor | disabled |
| Main EQ | disabled, flat |
| Main Limiter | enabled, −3 dB |
| Group / Aux master fader | 1.0 (unity) |
| Group / Aux master mute | Off |
| Monitor master fader | 1.0 (unity) |

### Anti-click / anti-zipper

| Event | Ramp time |
|---|---|
| Any fader move | 20 ms |
| Any mute toggle (channel / group / aux / main) | 30 ms |

These are short enough to feel instant but long enough to suppress the
discontinuity click of a hard step.

---

## 7. Limits

| | Min | Max |
|---|---|---|
| Channels | 1 | 128 |
| Aux buses | 0 | 32 |
| Groups | 0 | 32 |
| EQ bands per strip | — | 4 (Low / Low-Mid / Hi-Mid / High) |

These are **construction-time properties** — they define how the mixer is
built and require restarting the flow to change:

- channel, aux-bus and group counts
- aux send pre/post-fader
- sample rate
- DSP backend (strom-dsp or LSP LV2, see below)
- Force Live, Latency, Internal Bus Latency and Min Upstream Latency

Everything else (faders, mutes, send levels, processing parameters,
routing switches, PFL/AFL) is live-editable.

### DSP backend

The gate, compressor, EQ and limiter come from one of two DSP backends,
chosen with the mixer's **DSP Backend** property:

| Backend | What it is |
|---|---|
| **strom-dsp** (default) | Built into Strom. Nothing to install. |
| **LSP LV2** | The external LSP plugin suite, as LV2 plugins. Not shipped with Strom: install it yourself, see below. |

A mixer with no DSP Backend set, or with a value Strom does not know, uses
strom-dsp. A flow that names LSP LV2 keeps it. Strom no longer ships the Rust
backend (lsp-plugins-rs); a flow saved with it uses strom-dsp.

LSP LV2 was called `lv2` in earlier versions; its value is now `lsp-lv2`.
Strom still reads `lv2` (and `rust`), and rewrites them to `lsp-lv2` (and
`stromdsp`) when it loads a flow or receives one through the API, so the
flow is saved with the new value.

#### Using the LSP plugins (LSP LV2)

Strom does not ship the LSP plugins, in any package or Docker image. To use
them, install them on the host next to Strom:

1. Install the LSP LV2 plugins. On Debian and Ubuntu: `apt install lsp-plugins-lv2`.
   On other systems, get them from the LSP project.
2. Make sure GStreamer has its LV2 wrapper (the `lv2` plugin in
   gst-plugins-bad), and that it finds the plugins. Check with
   `gst-inspect-1.0 lsp-plug-in-plugins-lv2-compressor-stereo`. If the
   plugins are installed outside the standard LV2 paths, point `LV2_PATH`
   at them.
3. Restart Strom, then set **DSP Backend** to **LSP LV2** on the mixer and
   restart the flow.

The mixer uses the stereo gate, compressor, parametric equalizer x8 and
limiter. If one of them is missing, that stage passes audio through
unprocessed and Strom logs an error naming it. The flow still runs, so check
the log after switching.

In Docker, build your own image on top of Strom's and install the plugins
there; the base image is Ubuntu.

On strom-dsp, compared with LSP LV2 and the removed Rust backend:

- **Compressor threshold**: the same scale. A threshold sounds the same as
  it did on Rust or LSP LV2.
- **Limiter**: holds its threshold as a ceiling, with a 20 ms release.
- **Latency**: the main limiter looks ahead 5 ms, also while it is disabled,
  so the main output is 5 ms later than on LSP LV2.
- **Enable / disable**: switching gate, compressor, EQ or limiter on or off
  fades instead of switching hard.

---

## 8. Glossary

| Term | Meaning |
|---|---|
| **Pre-fader** | Tapped *before* the channel fader and mute — independent of them. |
| **Post-fader** | Tapped *after* the channel fader and mute — tracks them. |
| **PFL** | Pre-Fader Listen. Solo-style listen tap from before the fader. |
| **AFL** | After-Fader Listen. Solo-style listen tap from after the fader. |
| **Solo bus** | Internal mix that sums all active PFL + AFL taps, from channels and from aux/group masters. |
| **Monitor bus** | The bus driving the operator's control-room / headphone output. Automatically fed by Main, or by Solo when any PFL/AFL (channel, aux or group) is engaged. |
| **Group / Subgroup** | A stereo sub-master that channels can be routed into. Has its own output **and** feeds Main. |
| **Aux bus** | A stereo send bus, independent of Main. Used for FX, monitors, IEMs, recorders. Each channel has its own send level into each aux. |
| **Route to Main / Group** | A simple on/off routing switch. The destination bus's master fader sets the final level. |
