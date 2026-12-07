# Latency-aware bitrate control

inayayousfi directed the work and made every decision.
GPT-6.1 Sol, running in OpenCode, carried inayayousfi's decisions out.

## Ownership and compatibility

The client is the control application. It stores a shared maximum delay, initially 100 ms, and sends it when launching the player. The player receives and presents the stream. Player core calculates playback measurements and bounded reports; host core owns baselines, budgets, scoring, and bitrate decisions. Platform adapters supply native timestamps and apply encoder settings.

The network protocol is 3.0 and the client-player process protocol is 5. Older network peers are rejected during initial version negotiation. Host, player, and client must be rebuilt together.

## Measurements

Startup uses eight small request/reply exchanges, spaced 25 ms apart, before the existing bandwidth probe. Another eight exchanges follow that probe to refresh clock alignment before media starts.

During normal play, the player reports the largest measured delay and the 75th percentile delay of each 500 ms interval. When two frames fail before the interval ends, the player reports at once, at most every 150 ms, because the link has just lost capacity and every frame sent at the old rate until the host hears of it fails too. Bitrate control and the session limit read the 75th percentile. A brief wireless stall or a repaired frame delays a few frames in a row, under a quarter of an interval. A bitrate the link cannot drain quickly after such a stall delays far more of them. Video measures capture to presentation, or labelled presentation submission when confirmed display feedback is unavailable. Repeated source captures do not create additional delay samples. Audio estimates capture to playback from submission time and the queued audio duration. Input measures local event to host acknowledgement, including local queueing. Pending acknowledgements report elapsed waiting time as an estimate.

A capture or encoder stall on the host reaches the player as extra video delay, but a lower bitrate cannot remove it. The host therefore tracks the 75th percentile capture-to-encoded time of fresh frames in each report interval, treats the lowest such value as usual, and subtracts the excess of the current and previous intervals, whichever is larger, from the reported video delay before the bitrate control reads it.

Clock uncertainty accompanies media measurements. Clock estimates expire after five seconds. Missing measurements are unavailable, not zero delay; inactive audio and input do not count as failures. Input acknowledgement does not prove that the game responded, and queued audio does not prove its physical playback time.

## Baselines and budgets

Video, active audio, and active input each have a separate baseline. Network round-trip delay is not a fourth enforced budget and does not steer bitrate while media delay is measured, because it also rises with Wi-Fi power saving and delayed acknowledgements.

Each channel keeps its last five valid reports taken after one second of settling and confirmation that the player has presented the current bitrate. The second-lowest of those five reports sets the baseline. Later reports can lower a baseline but cannot raise it. A newly active channel holds bitrate increases until it has a baseline.

For each channel:

```text
budget = min(client maximum delay, baseline + max(baseline, 20 ms))
```

For a budget above baseline:

```text
pressure = max(0, observed delay - baseline) / (budget - baseline)
```

When the absolute limit leaves no allowance above baseline, pressure is observed delay divided by budget. The highest active-channel pressure governs control. Clock uncertainty remains visible but is not itself counted as observed delay.

## Bitrate limit and recovery

A session starts at 70% of the capacity measured by the startup probe, and that measurement is the first limit. The probe never sends faster than the user's maximum, so a probe that reaches 90% of that maximum starts the session at the maximum. Only one controller governs rate: the QUIC transport uses a fixed window, so video is never held back by a second control loop.

Two consecutive excessive-delay reports cut bitrate by 25%, or by 4% for the first cut of an incident close to the latency limit. A further cut within eight seconds needs 25% more pressure than the previous cut, because delay that a cut did not reduce may have another cause. The first cut of an incident records the bitrate as the latency limit. Further cuts within 10 seconds belong to the same incident and leave the limit unchanged, because a stall at the source says nothing about the link. Delivery and sender-pressure responses stay active alongside delay.

Bitrate rises only while every active channel has a measurement and pressure is below 0.5. A report at or above 0.5 pauses the wait for the next rise without clearing it. A rise near a limit waits 15 seconds and adds 2%. A failed rise, or a delay cut within 60 seconds of a bitrate change, doubles that wait up to ten minutes and resets the step. A passing rise at or above the limit halves the wait and doubles the step up to 16%. The steady bitrate is 96% of the lower of the delivery and latency limits. A limit does not expire with time. Below 90% of a limit, each step is checked for 1.5 seconds. Closer to a limit, each step is checked for 5 seconds and increases 2%.

An incident at a bitrate held for at least 60 seconds still cuts bitrate, but it lowers no limit: the bitrate returns after the normal five-second wait, because a bitrate that held that long did not cause the incident.

A step that fails returns to 96% of the failed bitrate. A first failure near a known limit counts the same way, so a small disturbance costs 4% rather than 25%. A second failure soon after it is treated as real trouble and cuts harder. The wait before the next step near the limit starts at 15 seconds and doubles after each failure, up to 10 minutes. A validated step more than 5% above the limit proves the connection improved, so the delivery limit is forgotten and the wait resets.

The score combines latency and quality for display:

```text
latency preference = 1 - clamp(highest pressure, 0, 1)
quality preference = sqrt(clamp(bitrate / quality reference, 0, 1))
score = 0.6 * latency preference + 0.4 * quality preference
```

The score does not decide increases, because ordinary delay jitter is far larger than the score change from one bitrate step.

## Recovery after a collapse

The host remembers the highest bitrate it held for 20 seconds without a cut. When the bitrate falls below half of that and the link is healthy again, limits learned during the collapse are forgotten and bitrate climbs back in ordinary recovery steps. A cut during that climb lowers the remembered bitrate by 25%, but not below the bitrate that failed, and delays the next climb by 30 seconds. That delay doubles with each failure up to 10 minutes, so a link that really became slower settles quickly.

## Loss on the link

When both ends support it, the player asks the host to send missing chunks again and holds newer frames until the repair arrives, at most 16 frames. A frame waits long enough for a second request when the first repair is lost too: at least 50 ms, at most 120 ms. The host keeps its 32 newest frames for this and limits resends to a quarter of the target, with a floor of 2 Mbit/s. A repaired frame counts as neither lost nor late at the player. The host counts the chunks the player asks for, once per frame. Loss that repair hides lowers the bitrate by 10% when two reports in a row lose at least 8 chunks, at least 0.1% of the chunks sent, and more than twice the lowest loss of the last ten reports, which is the loss that stays at every bitrate. A wireless stall makes the player ask again for a few chunks that still arrive, which is why a few chunks never count and nothing counts before ten reports exist. When such loss continues right after the cut it caused, it does not depend on the bitrate, and repaired loss is ignored below the bitrate before that cut. Requests travel as datagrams, because a reliable stream would hold them behind its retransmission timer. A player cannot ask for a frame it never heard of, so at low frame rates the host repeats a frame's last chunk 20 ms later to announce it.

A keyframe depends on nothing before it. The player therefore releases a complete keyframe at once, stops waiting for older frames, and does not treat the frames the host skipped before it as a loss.

A frame's assembly deadline does not run while the link delivers nothing, because a silent link is delaying chunks rather than losing them. With resends, a frame still waits at most twice its normal budget. Loss above 10% of a report's chunks cuts at once. Smaller loss cuts only when the report before it also had loss, so a passing burst costs nothing and continuing loss costs at most one extra report of reaction time.

The encoder sends less than its target when the picture needs less. A cut for mild loss or delay therefore starts from the rate that arrived when it is lower than the target, but never from less than three quarters of the target, because heavy loss also lowers what arrives. A cut for heavy loss starts from the target.

While a report shows loss, its delay neither cuts the bitrate nor sets a latency limit, because frames waiting for repairs are late at any bitrate and the loss rule already answers that report. The session termination rule still reads that delay.

## Below the encoder's smallest frame

An encoder has a smallest possible frame for a given scene, so its output stops following a target below that size. The host then skips frames instead of exceeding the target. A frame is skipped while encoded data is more than 100 ms of the target ahead of the target rate, and that lead stops at one second of the target. An encoder within its target loses no frames.

The host also encodes a smaller picture when the bitrate is low, and the player scales it up. It picks the largest of 1, 3/4, 1/2, 3/8 and 1/4 of the display size that keeps enough bits per pixel, leaves a size at once when the bitrate falls, and returns to a larger one only after the bitrate has allowed it for two seconds. When more than a tenth of the frames in one second are skipped, the picture is too large for the content at that bitrate: the host moves to the next smaller size and does not return until the bitrate has risen by half. Each size change opens a new encoder, which starts with a keyframe. A bitrate change keeps the running encoder and sends no keyframe; on Windows this relies on the patched FFmpeg port in `vcpkg-ports/ffmpeg`.

## Session termination

After minimum bitrate takes effect and settles, five seconds of uninterrupted reports above the client's maximum delay for any one active channel ends the session. Delay above the budget but within that maximum keeps reducing bitrate without ending the session, because on a slow link one frame's transfer alone can exceed the budget. A healthy or missing measurement for that channel, a report gap longer than two seconds, or a bitrate change resets its failure timer.

The player also ends the session after ten seconds in which frames keep failing and none completes. A host that sends nothing does not count, so a display change or locked desktop does not end the session.

For a delay failure, the host sends a structured failure. The player stops instead of automatically reconnecting, and the client displays the failing channel, measured delay, budget, absolute limit, baseline, estimate status, and unsuccessful reduction to 1 Mbit/s.

Tests cover the calculations, recovery sequences, behavior on a simulated noisy link, protocol fixtures, clock exchanges, and delivery of the terminal failure to player core. `apps/rustconsole-lab` measures a real stream without a display. Neither establishes physical playback, compositor timing, or gameplay performance.
