# Benchmark report

OpenSSH, Eternal Terminal (ET), mosh and rsh over UDP/TCP are compared on
isolated Docker server/client links. All tables and charts use the
[committed measurement snapshots](docs/bench/data/v0.4.2).

## Measurement scope

Static tests use **four parallel jobs and two evaluations per case**.
Ten network profiles and three full-screen workloads (`compress`, `bandwidth`,
and `agent`) request 60 FPS in 100×30 terminals. The 700 jobs comprise
render 300, link-switch 150, echo 100, bulk-output 100,
connectivity 40 and ten-session memory 10 observations.
Every attempted job remains in the data, including failures and missing values.

Moving observations are separate: two evaluations per scene/cohort, each 60 s
with two shared 30-second cycles. Four sessions run concurrently. One cohort
compares SSH/ET/mosh/rsh UDP, the other SSH/ET/mosh/rsh TCP; their shared
reference tools are not pooled across cohorts. A 403×32 virtual viewer is
drained continuously, with actual 100×30 workload PTYs checked separately.

**1% low, 5% low and average FPS are primary; network efficiency and CPU/RSS are secondary.**
No aggregate score or universal advantage follows from one metric.

### Environment and workloads

The shared host has an Apple M5 with four performance cores, six efficiency
cores and 32 GiB RAM. Four jobs do not establish physical core affinity. The
[environment manifest](docs/bench/data/v0.4.2/environment.json) records the
host/VM, package versions, executable identities and actual test commands.
Other local services remain running; host scheduling can vary.

Each job has its own shaped link:
- `compress`: a compressible full-screen dashboard table with changing counters and bars.
- `bandwidth`: an incompressible full-screen stress test changing every cell with random characters and colors.
- `agent`: a Claude Code / Ink-style coding agent TUI cycling through Thinking spinner updates, token-by-token 24-bit RGB code and prose streaming, and scrolling diff review above a bordered prompt box and status footer.

SSH/ET frame headers in static tests are observed in the raw-output reader;
mosh/rsh headers are observed after pyte reconstructs terminal differences.
Header arrival can precede remaining cells, and emulator scheduling contributes
to these measurements. These are terminal-observer results, not GPU presentation
or a complete-body oracle. No historical dataset supplies values to the tables below.

### Metrics and aggregation

- **Paced FPS & burst exclusion:** Buffered frames flushed in a post-stall burst
  do not count as real-time frame delivery. A single-frame-credit leaky bucket
  at the target cadence (`60 FPS`) absorbs normal OS/PTY scheduling jitter while
  discarding buffered catch-up bursts, and caps all reported FPS and percentile
  lows at the requested `60.0 FPS` ceiling.
- **Avg FPS** is the arithmetic mean of each run's paced displayed frames divided
  by its observation duration. **Median FPS** is the median of those run
  averages. The opening table shows both; FPS charts use the median.
- **1% / 5% low** are `min(scene_fps, 1000 / p99(gap_ms))` and
  `min(scene_fps, 1000 / p95(gap_ms))` using nearest-rank percentiles over
  available runs' paced inter-frame gaps pooled together. Startup/end boundary
  gaps are excluded from lows.
- **Age** is the median of each run's median generation-to-observation
  time; it includes processing and queueing and is not RTT. Static windows
  begin at the first observed frame; late backlog is not drained into FPS.
- **Network** is received interface traffic at the client, in decimal
  kbit/s, including protocol overhead. KiB/frame is computed per run against
  paced displayed frames and then medianed. Packet counts include inbound and
  outbound interface traffic.
- **RSS** is a halfway-through-render sample, in MiB (KiB / 1024), medianed
  across runs; not peak RSS or PSS. Client and server are separate. Server
  process selection includes sshd's listener, ET's shared daemon and
  terminal, mosh-server, or rsh's shared serve process; shells are excluded.
- Other scalar values are medians of available results. Successful/total
  counts, timeouts and collection failures are preserved below. A missing
  observation is never a zero or proof of successful recovery.
- CPU is percent of one core over a render window, not total machine load.

Metric implementations: [agent.py](benchmark/lab/agent.py),
[pooled lows and summaries](benchmark/lab/lab.py),
[original charts](benchmark/lab/charts.py), and
[report generator](benchmark/lab/report.py).

### Static network profiles

`tc netem` applies delay and independent random loss in both directions;
rate limits below apply server → client. RTT is the nominal delay total,
before queueing. No bandwidth cap means no configured rate limit.


| Profile | Conditions |
| --- | --- |
| lan | LAN |
| wan | RTT 100 ms |
| mid5 | 5 Mbit/s · RTT 100 ms |
| lowbw | 1 Mbit/s · RTT 100 ms |
| verylow | 256 kbit/s · RTT 100 ms |
| slow64k | 64 kbit/s · RTT 100 ms |
| mobile | 512 kbit/s · RTT 200 ms · 1% loss |
| badmobile | 256 kbit/s · RTT 400 ms · 2% loss |
| highlat | RTT 300 ms |
| lossy | 2% loss · RTT 100 ms |

## 1. Dashboard rendering

Full-strength color shows median FPS; 5% and 1% lows use progressively softer shades.
All five transports and all ten static profiles are included; two runs per case were attempted.


![Dashboard FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.2/fps-dashboard.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 60.0 | 60.0 | 47.2 | 51.5 | 1 | 167 | 2.99 | 5.93 |
| LAN | rsh (TCP) | 2/2 | 59.8 | 59.8 | 48.5 | 52.4 | 1 | 178 | 2.98 | 5.53 |
| LAN | OpenSSH | 2/2 | 60.0 | 60.0 | 49.3 | 52.4 | 1 | 2482 | 7.37 | 18.48 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 48.8 | 51.8 | 1 | 2446 | 18.10 | 14.72 |
| LAN | mosh | 2/2 | 46.3 | 46.3 | 37.3 | 40.7 | 10 | 236 | 15.43 | 10.50 |
| RTT 100 ms | rsh (UDP) | 2/2 | 58.2 | 58.2 | 31.8 | 45.5 | 52 | 164 | 3.00 | 6.04 |
| RTT 100 ms | rsh (TCP) | 2/2 | 59.7 | 59.7 | 42.7 | 48.3 | 52 | 178 | 2.97 | 5.50 |
| RTT 100 ms | OpenSSH | 2/2 | 59.7 | 59.7 | 44.2 | 49.5 | 52 | 2514 | 7.38 | 18.51 |
| RTT 100 ms | ET | 2/2 | 59.0 | 59.0 | 40.5 | 49.8 | 52 | 2467 | 18.11 | 14.87 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.4 | 17.8 | 60 | 103 | 14.54 | 10.44 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.7 | 59.7 | 44.8 | 48.5 | 53 | 168 | 2.96 | 5.55 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.8 | 59.8 | 45.0 | 48.5 | 52 | 178 | 2.98 | 5.55 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 59.6 | 59.6 | 46.3 | 50.8 | 59 | 2508 | 7.38 | 18.48 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 58.8 | 58.8 | 32.7 | 48.5 | 60 | 2470 | 17.18 | 14.55 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.6 | 18.6 | 17.5 | 17.8 | 62 | 102 | 14.47 | 10.55 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.7 | 59.7 | 43.5 | 49.3 | 55 | 169 | 2.99 | 5.60 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.7 | 59.7 | 46.5 | 49.8 | 56 | 178 | 2.97 | 5.49 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 16.1 | 16.1 | 6.4 | 6.9 | 1740 | 976 | 7.65 | 19.36 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 19.1 | 19.1 | 6.7 | 7.3 | 2001 | 976 | 17.10 | 14.90 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 17.9 | 17.9 | 16.9 | 17.2 | 66 | 98 | 14.47 | 10.45 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 58.5 | 58.5 | 33.9 | 47.2 | 64 | 168 | 2.96 | 5.59 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 58.2 | 58.2 | 33.7 | 46.5 | 64 | 183 | 2.97 | 6.05 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 6.0 | 6.0 | 2.6 | 5.2 | 3798 | 248 | 7.38 | 19.48 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 6.1 | 6.1 | 3.5 | 4.2 | 3812 | 249 | 18.08 | 14.13 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 15.6 | 15.6 | 14.2 | 14.6 | 83 | 88 | 14.44 | 10.42 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 15.7 | 15.7 | 11.0 | 11.9 | 116 | 60 | 2.98 | 5.58 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 15.3 | 15.3 | 6.1 | 11.5 | 210 | 64 | 3.01 | 5.65 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 1.4 | 1.4 | 1.1 | 1.2 | 4222 | 61 | 7.38 | 19.40 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 1.5 | 1.5 | 0.9 | 1.1 | 4641 | 60 | 17.66 | 13.28 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 10.1 | 10.1 | 7.0 | 8.1 | 157 | 60 | 14.55 | 10.41 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 56.0 | 56.0 | 24.2 | 47.8 | 108 | 306 | 3.07 | 5.66 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 32.5 | 32.5 | 3.7 | 8.7 | 116 | 166 | 3.05 | 5.48 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 6.6 | 6.6 | 1.8 | 2.6 | 2754 | 468 | 7.65 | 19.92 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 9.0 | 9.0 | 1.4 | 3.6 | 2979 | 500 | 18.11 | 15.01 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 8.8 | 8.8 | 4.5 | 8.3 | 123 | 48 | 14.53 | 10.40 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 26.5 | 26.5 | 1.8 | 31.1 | 217 | 156 | 3.20 | 6.03 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 26.1 | 26.1 | 2.6 | 6.1 | 222 | 144 | 3.10 | 5.56 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 2.7 | 2.7 | 0.4 | 0.6 | 3224 | 250 | 7.46 | 19.55 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 3.0 | 3.0 | 0.5 | 0.8 | 3113 | 249 | 16.26 | 14.55 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.5 | 4.5 | 2.3 | 4.5 | 234 | 26 | 14.36 | 10.29 |
| RTT 300 ms | rsh (UDP) | 2/2 | 59.6 | 59.6 | 43.9 | 48.8 | 152 | 167 | 2.99 | 5.55 |
| RTT 300 ms | rsh (TCP) | 2/2 | 58.5 | 58.5 | 36.2 | 48.3 | 152 | 178 | 2.97 | 5.52 |
| RTT 300 ms | OpenSSH | 2/2 | 58.0 | 58.0 | 24.0 | 46.3 | 152 | 2508 | 7.42 | 18.53 |
| RTT 300 ms | ET | 2/2 | 52.5 | 52.5 | 11.9 | 48.8 | 152 | 2464 | 16.66 | 15.58 |
| RTT 300 ms | mosh | 2/2 | 6.6 | 6.6 | 6.3 | 6.4 | 162 | 37 | 14.46 | 10.27 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 58.0 | 58.0 | 40.3 | 47.8 | 52 | 328 | 3.04 | 5.92 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 34.2 | 34.2 | 4.8 | 12.5 | 56 | 138 | 3.03 | 5.91 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 15.0 | 15.0 | 4.2 | 4.9 | 1341 | 1289 | 7.43 | 19.20 |
| 2% loss · RTT 100 ms | ET | 2/2 | 19.8 | 19.8 | 4.9 | 6.5 | 424 | 1603 | 16.53 | 14.92 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 17.1 | 17.1 | 3.7 | 17.5 | 60 | 101 | 14.54 | 10.71 |

## 2. Random full-screen rendering

Every cell changes each frame. This workload compresses less effectively
and exposes a different bandwidth and frame-gap tradeoff than the dashboard.


![Random-screen FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.2/fps-random.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 59.6 | 59.6 | 41.8 | 49.3 | 3 | 2651 | 3.02 | 5.67 |
| LAN | rsh (TCP) | 2/2 | 59.7 | 59.7 | 44.4 | 48.5 | 3 | 2600 | 3.04 | 5.66 |
| LAN | OpenSSH | 2/2 | 60.0 | 60.0 | 47.2 | 52.1 | 1 | 5782 | 7.37 | 18.50 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 48.3 | 51.8 | 1 | 5721 | 17.62 | 17.11 |
| LAN | mosh | 2/2 | 46.1 | 46.1 | 37.0 | 41.0 | 12 | 2002 | 15.01 | 10.41 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.2 | 59.2 | 32.8 | 45.5 | 54 | 2687 | 3.01 | 5.69 |
| RTT 100 ms | rsh (TCP) | 2/2 | 57.5 | 57.5 | 29.9 | 44.8 | 54 | 2598 | 3.04 | 5.65 |
| RTT 100 ms | OpenSSH | 2/2 | 58.8 | 58.8 | 31.0 | 46.9 | 52 | 5798 | 7.44 | 18.57 |
| RTT 100 ms | ET | 2/2 | 56.5 | 56.5 | 18.6 | 47.4 | 52 | 5718 | 17.76 | 16.33 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.3 | 17.8 | 62 | 816 | 14.44 | 10.44 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 58.7 | 58.7 | 28.4 | 46.7 | 63 | 2675 | 3.01 | 5.79 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 56.9 | 56.9 | 24.6 | 45.2 | 64 | 2586 | 3.07 | 5.71 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 49.8 | 49.8 | 35.7 | 41.0 | 777 | 4849 | 7.37 | 18.53 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 45.6 | 45.6 | 24.1 | 28.1 | 838 | 4828 | 18.10 | 16.99 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 17.7 | 17.7 | 16.1 | 16.5 | 70 | 769 | 14.45 | 10.43 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 24.2 | 24.2 | 19.9 | 21.3 | 100 | 932 | 2.97 | 5.64 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 24.2 | 24.2 | 13.3 | 20.1 | 118 | 936 | 3.03 | 5.69 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 8.2 | 8.2 | 6.3 | 6.4 | 2962 | 978 | 7.52 | 20.18 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 8.9 | 8.9 | 4.5 | 5.9 | 3124 | 978 | 16.52 | 14.72 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 16.2 | 16.2 | 14.8 | 15.4 | 104 | 701 | 14.60 | 10.47 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 6.3 | 6.3 | 5.0 | 5.7 | 221 | 245 | 2.98 | 6.12 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 6.2 | 6.2 | 5.7 | 5.9 | 340 | 250 | 3.02 | 5.62 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 2.1 | 2.1 | 1.3 | 1.6 | 3494 | 250 | 7.39 | 19.61 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 2.3 | 2.3 | 1.4 | 1.5 | 3496 | 250 | 18.08 | 14.99 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 5.6 | 5.6 | 4.0 | 4.0 | 480 | 241 | 15.03 | 11.02 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 1.2 | 1.2 | 0.9 | 0.9 | 624 | 64 | 2.93 | 5.68 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 1.4 | 1.4 | 0.8 | 1.0 | 1438 | 62 | 3.03 | 6.31 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 0.6 | 0.6 | — | — | 4058 | 62 | 7.38 | 19.57 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 0.7 | 0.7 | 0.4 | 0.4 | 5192 | 61 | 16.96 | 13.06 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 1.5 | 1.5 | 1.5 | 1.5 | 3973 | 64 | 14.94 | 13.07 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 10.1 | 10.1 | 2.6 | 4.9 | 191 | 440 | 3.32 | 5.66 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 9.1 | 9.1 | 2.9 | 3.5 | 229 | 426 | 2.95 | 5.73 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 4.4 | 4.4 | 2.3 | 3.5 | 3477 | 501 | 7.41 | 19.64 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 3.8 | 3.8 | 1.0 | 1.2 | 3874 | 502 | 18.15 | 13.78 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 7.3 | 7.3 | 2.6 | 4.7 | 198 | 336 | 14.46 | 10.44 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 4.1 | 4.1 | 1.3 | 1.7 | 376 | 202 | 3.23 | 5.69 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 4.2 | 4.2 | 0.9 | 1.7 | 516 | 208 | 3.04 | 6.20 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 1.7 | 1.7 | 0.4 | 0.6 | 3719 | 250 | 7.41 | 19.49 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 1.8 | 1.8 | 0.5 | 0.7 | 4456 | 248 | 16.65 | 14.66 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.2 | 4.2 | 2.2 | 2.3 | 384 | 188 | 14.43 | 10.38 |
| RTT 300 ms | rsh (UDP) | 2/2 | 59.2 | 59.2 | 34.4 | 46.3 | 154 | 2717 | 3.01 | 5.81 |
| RTT 300 ms | rsh (TCP) | 2/2 | 51.8 | 51.8 | 11.3 | 42.4 | 154 | 2422 | 3.10 | 5.82 |
| RTT 300 ms | OpenSSH | 2/2 | 54.9 | 54.9 | 12.2 | 44.1 | 152 | 5796 | 7.71 | 18.69 |
| RTT 300 ms | ET | 2/2 | 38.9 | 38.9 | 3.4 | 42.9 | 152 | 5740 | 16.25 | 16.33 |
| RTT 300 ms | mosh | 2/2 | 6.6 | 6.6 | 6.3 | 6.4 | 161 | 284 | 14.64 | 10.20 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 55.4 | 55.4 | 30.8 | 45.0 | 54 | 5171 | 3.54 | 6.10 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 18.9 | 18.9 | 3.4 | 5.5 | 69 | 1408 | 3.39 | 6.62 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 7.5 | 7.5 | 2.7 | 3.2 | 3791 | 1010 | 7.65 | 19.86 |
| 2% loss · RTT 100 ms | ET | 2/2 | 9.2 | 9.2 | 3.1 | 4.8 | 1378 | 1358 | 18.18 | 15.18 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 14.8 | 14.8 | 3.7 | 6.2 | 62 | 793 | 14.43 | 10.89 |

## 3. Coding agent TUI rendering & network efficiency

The `agent` profile models an Ink-based coding assistant (Claude Code style):
synchronized redraws of the active response block, 24-bit RGB syntax-highlighted
code, scrolling diff hunks, and a dynamic spinner/prompt/status footer. Because
rsh hashes unchanged rows, scrolls moved transcript regions in place, and jumps
across unchanged columns (`CHA`) to patch only modified cells before `zstream`
compression, wire traffic drops by an order of magnitude compared with byte-stream
transports while sustaining full frame rate.


![Coding agent TUI FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.2/fps-agent.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 59.9 | 59.9 | 48.5 | 52.1 | 1 | 83 | 2.98 | 5.52 |
| LAN | rsh (TCP) | 2/2 | 59.9 | 59.9 | 47.4 | 52.4 | 1 | 96 | 3.00 | 6.02 |
| LAN | OpenSSH | 2/2 | 60.0 | 60.0 | 49.3 | 52.4 | 1 | 1861 | 7.37 | 18.50 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 47.8 | 51.3 | 1 | 1842 | 17.59 | 14.52 |
| LAN | mosh | 2/2 | 45.7 | 45.7 | 36.5 | 40.0 | 10 | 133 | 15.21 | 10.48 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.8 | 59.8 | 44.6 | 48.8 | 52 | 83 | 2.98 | 5.54 |
| RTT 100 ms | rsh (TCP) | 2/2 | 59.7 | 59.7 | 43.3 | 48.5 | 52 | 94 | 2.99 | 5.59 |
| RTT 100 ms | OpenSSH | 2/2 | 59.9 | 59.9 | 45.5 | 49.3 | 51 | 1885 | 7.39 | 18.52 |
| RTT 100 ms | ET | 2/2 | 59.5 | 59.5 | 44.4 | 49.3 | 52 | 1862 | 17.15 | 14.10 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.3 | 17.7 | 60 | 58 | 14.73 | 10.46 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.7 | 59.7 | 44.6 | 49.0 | 52 | 83 | 2.99 | 5.52 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.8 | 59.8 | 44.8 | 47.6 | 52 | 94 | 3.00 | 5.53 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 59.8 | 59.8 | 45.2 | 49.8 | 58 | 1886 | 7.37 | 18.50 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 59.2 | 59.2 | 39.2 | 48.3 | 58 | 1862 | 17.61 | 14.41 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.4 | 17.6 | 60 | 57 | 14.73 | 10.41 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.5 | 59.5 | 37.9 | 48.8 | 53 | 84 | 2.98 | 5.55 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.9 | 59.9 | 45.7 | 48.8 | 53 | 93 | 3.01 | 5.55 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 26.9 | 26.9 | 6.8 | 8.1 | 1045 | 979 | 7.38 | 18.82 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 30.9 | 30.9 | 8.3 | 19.4 | 1203 | 976 | 17.61 | 15.32 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.4 | 18.4 | 16.9 | 17.3 | 63 | 54 | 14.77 | 10.43 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 58.8 | 58.8 | 32.2 | 48.5 | 58 | 84 | 2.99 | 5.47 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 56.0 | 56.0 | 26.6 | 46.5 | 58 | 90 | 3.02 | 5.64 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 9.3 | 9.3 | 1.9 | 5.3 | 2926 | 250 | 7.49 | 19.33 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 9.9 | 9.9 | 5.3 | 6.9 | 3098 | 250 | 17.87 | 13.67 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 17.0 | 17.0 | 13.6 | 14.7 | 72 | 50 | 14.74 | 10.40 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 43.5 | 43.5 | 21.2 | 38.3 | 115 | 62 | 3.00 | 6.22 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 36.6 | 36.6 | 12.0 | 28.4 | 202 | 64 | 3.00 | 6.04 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 2.5 | 2.5 | 1.5 | 1.7 | 3641 | 62 | 7.36 | 19.38 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 2.6 | 2.6 | 1.8 | 1.8 | 4260 | 60 | 18.07 | 14.49 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 13.1 | 13.1 | 8.0 | 9.3 | 100 | 40 | 14.77 | 10.40 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 58.5 | 58.5 | 40.7 | 47.6 | 105 | 153 | 3.00 | 5.63 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 42.9 | 42.9 | 3.7 | 19.3 | 106 | 87 | 3.01 | 5.56 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 7.5 | 7.5 | 1.6 | 3.1 | 1345 | 457 | 7.75 | 19.46 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 7.9 | 7.9 | 1.8 | 2.8 | 2164 | 468 | 16.88 | 14.40 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 9.1 | 9.1 | 3.2 | 8.9 | 116 | 27 | 14.77 | 10.42 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 51.0 | 51.0 | 27.9 | 44.1 | 208 | 152 | 3.05 | 6.09 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 1/2 | 26.9 | 26.9 | 2.1 | 6.7 | 213 | 85 | 3.02 | 5.59 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 4.3 | 4.3 | 0.9 | 1.6 | 2327 | 229 | 7.51 | 19.53 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 5.6 | 5.6 | 0.8 | 1.8 | 3538 | 230 | 17.09 | 14.10 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.3 | 4.3 | 1.2 | 4.5 | 226 | 20 | 14.76 | 10.51 |
| RTT 300 ms | rsh (UDP) | 2/2 | 59.5 | 59.5 | 43.1 | 48.8 | 152 | 83 | 3.00 | 5.60 |
| RTT 300 ms | rsh (TCP) | 2/2 | 58.6 | 58.6 | 44.4 | 49.3 | 152 | 94 | 3.02 | 5.94 |
| RTT 300 ms | OpenSSH | 2/2 | 59.5 | 59.5 | 43.7 | 48.3 | 152 | 1886 | 7.36 | 18.47 |
| RTT 300 ms | ET | 2/2 | 53.7 | 53.7 | 13.9 | 47.8 | 152 | 1861 | 16.23 | 14.40 |
| RTT 300 ms | mosh | 2/2 | 6.5 | 6.5 | 6.3 | 6.4 | 160 | 22 | 14.76 | 10.28 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 59.0 | 59.0 | 43.1 | 48.8 | 52 | 147 | 2.99 | 6.46 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 44.0 | 44.0 | 6.7 | 18.9 | 54 | 92 | 3.02 | 6.38 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 18.2 | 18.2 | 4.8 | 7.2 | 556 | 1366 | 7.45 | 18.92 |
| 2% loss · RTT 100 ms | ET | 2/2 | 19.5 | 19.5 | 4.9 | 6.2 | 268 | 1164 | 17.73 | 14.34 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 18.3 | 18.3 | 9.3 | 17.4 | 60 | 56 | 14.75 | 10.59 |

### Coding agent network efficiency vs OpenSSH, ET and mosh

For `RX vs SSH` and `RX vs ET`, ratios are `other / rsh` using unrounded median
interface bitrates (note that on bandwidth-capped links where SSH/ET saturate
the bottleneck at lower FPS, per-frame efficiency `KiB/frame` reflects the true
per-update payload ratio). Compared with mosh, `KiB/frame` compares wire bytes
spent per displayed update because mosh caps its frame cadence on high-RTT links.


![Coding agent TUI received KiB per displayed frame](docs/bench/v0.4.2/network-agent.svg)

![Coding agent TUI inbound and outbound packets per displayed frame](docs/bench/v0.4.2/packets-agent.svg)

| Link | rsh RX kbit/s | SSH RX kbit/s | ET RX kbit/s | mosh RX kbit/s | RX vs SSH | RX vs ET | rsh KiB/frame | KiB/frame vs SSH / ET / mosh |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | **83** | 1861 | 1842 | 133 | **22.42×** | **22.20×** | **0.17** | 22.40× / 22.16× / 2.10× |
| RTT 100 ms | **83** | 1885 | 1862 | 58 | **22.71×** | **22.43×** | **0.17** | 22.69× / 22.54× / 2.19× |
| 5 Mbit/s · RTT 100 ms | **83** | 1886 | 1862 | 57 | **22.73×** | **22.44×** | **0.17** | 22.71× / 22.61× / 2.17× |
| 1 Mbit/s · RTT 100 ms | **84** | 979 | 976 | 54 | **11.65×** | **11.62×** | **0.17** | 25.81× / 22.40× / 2.10× |
| 256 kbit/s · RTT 100 ms | **84** | 250 | 250 | 50 | **2.99×** | **2.99×** | **0.17** | 19.00× / 17.78× / 2.05× |
| 64 kbit/s · RTT 100 ms | **62** | 62 | 60 | 40 | **0.98×** | **0.97×** | **0.18** | 17.12× / 16.20× / 2.11× |
| 512 kbit/s · RTT 200 ms · 1% loss | **153** | 457 | 468 | 27 | **2.99×** | **3.06×** | **0.32** | 23.27× / 22.64× / 1.13× |
| 256 kbit/s · RTT 400 ms · 2% loss | **152** | 229 | 230 | 20 | **1.51×** | **1.52×** | **0.36** | 17.75× / 14.04× / 1.53× |
| RTT 300 ms | **83** | 1886 | 1861 | 22 | **22.72×** | **22.42×** | **0.17** | 22.72× / 24.86× / 2.41× |
| 2% loss · RTT 100 ms | **147** | 1366 | 1164 | 56 | **9.29×** | **7.92×** | **0.30** | 33.96× / 24.23× / 1.22× |

## 4. Frame age

![Dashboard median frame age by link and transport](docs/bench/v0.4.2/age.svg)

The rendering tables above include age for all scenes. The chart uses a log scale.

## 5. Network traffic and CPU

![Dashboard received KiB per displayed frame](docs/bench/v0.4.2/network.svg)

![Dashboard inbound and outbound packets per displayed frame](docs/bench/v0.4.2/packets.svg)

The render tables give RX kbit/s. Below: median per-run bytes/frame, packets/frame and CPU for each scene.

### Dashboard

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 0.34 | 1.00 | 1.00 | 1.09 | 1.46 |
| lan | rsh (TCP) | 0.36 | 1.00 | 1.00 | 0.92 | 1.23 |
| lan | OpenSSH | 5.05 | 2.17 | 1.29 | 0.23 | 0.29 |
| lan | ET | 4.98 | 1.58 | 1.04 | 0.42 | 0.51 |
| lan | mosh | 0.62 | 1.02 | 0.21 | 1.05 | 2.43 |
| wan | rsh (UDP) | 0.34 | 1.01 | 1.00 | 1.68 | 2.25 |
| wan | rsh (TCP) | 0.36 | 1.02 | 1.01 | 1.16 | 1.57 |
| wan | OpenSSH | 5.14 | 3.19 | 2.01 | 0.22 | 0.24 |
| wan | ET | 5.11 | 2.45 | 1.99 | 0.33 | 0.46 |
| wan | mosh | 0.67 | 0.99 | 0.48 | 0.59 | 2.24 |
| mid5 | rsh (UDP) | 0.34 | 1.01 | 1.00 | 1.52 | 2.03 |
| mid5 | rsh (TCP) | 0.36 | 1.01 | 1.00 | 1.31 | 1.75 |
| mid5 | OpenSSH | 5.14 | 3.13 | 2.00 | 0.31 | 0.24 |
| mid5 | ET | 5.13 | 2.57 | 1.95 | 0.38 | 0.41 |
| mid5 | mosh | 0.67 | 1.00 | 0.50 | 0.59 | 2.10 |
| lowbw | rsh (UDP) | 0.35 | 1.02 | 1.01 | 1.82 | 2.49 |
| lowbw | rsh (TCP) | 0.36 | 1.01 | 1.01 | 1.52 | 2.01 |
| lowbw | OpenSSH | 7.43 | 2.84 | 3.09 | 0.18 | 0.53 |
| lowbw | ET | 6.22 | 2.28 | 2.04 | 0.28 | 0.61 |
| lowbw | mosh | 0.67 | 1.00 | 0.49 | 0.61 | 2.38 |
| verylow | rsh (UDP) | 0.35 | 1.03 | 1.01 | 2.08 | 2.67 |
| verylow | rsh (TCP) | 0.38 | 1.23 | 1.02 | 1.91 | 2.54 |
| verylow | OpenSSH | 5.06 | 2.26 | 2.31 | 0.09 | 0.45 |
| verylow | ET | 4.98 | 1.97 | 1.81 | 0.24 | 0.59 |
| verylow | mosh | 0.69 | 1.06 | 0.53 | 0.71 | 2.83 |
| slow64k | rsh (UDP) | 0.46 | 1.06 | 1.02 | 0.74 | 1.35 |
| slow64k | rsh (TCP) | 0.51 | 1.40 | 1.01 | 0.72 | 1.32 |
| slow64k | OpenSSH | 5.14 | 3.65 | 4.00 | 0.04 | 0.41 |
| slow64k | ET | 4.92 | 2.20 | 2.30 | 0.26 | 0.66 |
| slow64k | mosh | 0.72 | 1.14 | 0.63 | 0.61 | 3.58 |
| mobile | rsh (UDP) | 0.67 | 1.96 | 1.02 | 2.06 | 2.78 |
| mobile | rsh (TCP) | 0.66 | 1.54 | 1.41 | 2.02 | 2.38 |
| mobile | OpenSSH | 9.42 | 4.26 | 4.46 | 0.29 | 1.56 |
| mobile | ET | 7.14 | 3.18 | 3.05 | 0.29 | 0.87 |
| mobile | mosh | 0.66 | 0.99 | 0.93 | 0.40 | 2.54 |
| badmobile | rsh (UDP) | 0.72 | 1.97 | 1.30 | 1.50 | 3.00 |
| badmobile | rsh (TCP) | 0.67 | 1.53 | 1.33 | 1.18 | 2.47 |
| badmobile | OpenSSH | 12.05 | 7.22 | 7.30 | 0.08 | 0.58 |
| badmobile | ET | 10.55 | 4.55 | 4.44 | 0.26 | 0.60 |
| badmobile | mosh | 0.68 | 1.06 | 1.01 | 0.31 | 3.06 |
| highlat | rsh (UDP) | 0.34 | 1.01 | 0.99 | 1.82 | 2.37 |
| highlat | rsh (TCP) | 0.37 | 1.01 | 1.00 | 1.27 | 1.71 |
| highlat | OpenSSH | 5.28 | 3.12 | 2.15 | 0.21 | 0.24 |
| highlat | ET | 5.73 | 2.70 | 2.13 | 0.32 | 0.43 |
| highlat | mosh | 0.68 | 0.98 | 0.97 | 0.26 | 2.00 |
| lossy | rsh (UDP) | 0.69 | 2.00 | 1.01 | 1.64 | 2.29 |
| lossy | rsh (TCP) | 0.49 | 1.36 | 1.16 | 0.93 | 1.54 |
| lossy | OpenSSH | 11.26 | 5.15 | 2.77 | 0.12 | 0.81 |
| lossy | ET | 9.75 | 4.06 | 2.44 | 0.25 | 0.46 |
| lossy | mosh | 0.72 | 1.12 | 0.55 | 0.61 | 2.26 |

### Random screen

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 5.43 | 4.87 | 1.04 | 1.89 | 2.45 |
| lan | rsh (TCP) | 5.32 | 1.04 | 2.05 | 1.90 | 2.47 |
| lan | OpenSSH | 11.77 | 3.11 | 1.77 | 0.18 | 0.23 |
| lan | ET | 11.65 | 1.88 | 1.83 | 0.39 | 0.44 |
| lan | mosh | 5.30 | 4.99 | 0.20 | 2.54 | 4.12 |
| wan | rsh (UDP) | 5.54 | 5.00 | 1.05 | 2.05 | 2.43 |
| wan | rsh (TCP) | 5.52 | 2.14 | 2.12 | 2.06 | 2.51 |
| wan | OpenSSH | 12.04 | 3.42 | 2.11 | 0.21 | 0.22 |
| wan | ET | 12.36 | 3.04 | 2.12 | 0.32 | 0.41 |
| wan | mosh | 5.27 | 4.97 | 0.50 | 1.11 | 3.12 |
| mid5 | rsh (UDP) | 5.57 | 5.02 | 2.10 | 2.09 | 2.34 |
| mid5 | rsh (TCP) | 5.55 | 2.53 | 3.57 | 2.12 | 2.37 |
| mid5 | OpenSSH | 11.90 | 4.57 | 4.19 | 0.38 | 0.25 |
| mid5 | ET | 12.91 | 4.86 | 4.08 | 0.39 | 0.40 |
| mid5 | mosh | 5.30 | 4.99 | 0.50 | 1.06 | 3.11 |
| lowbw | rsh (UDP) | 4.69 | 4.03 | 4.00 | 1.17 | 2.33 |
| lowbw | rsh (TCP) | 4.71 | 2.94 | 4.02 | 1.25 | 2.65 |
| lowbw | OpenSSH | 14.55 | 5.57 | 6.32 | 0.12 | 0.32 |
| lowbw | ET | 13.33 | 4.94 | 4.36 | 0.16 | 0.41 |
| lowbw | mosh | 5.28 | 4.98 | 0.50 | 1.18 | 3.55 |
| verylow | rsh (UDP) | 4.75 | 4.75 | 4.76 | 0.47 | 1.48 |
| verylow | rsh (TCP) | 4.93 | 4.52 | 5.00 | 0.48 | 1.57 |
| verylow | OpenSSH | 14.50 | 6.38 | 6.60 | 0.08 | 0.36 |
| verylow | ET | 13.30 | 4.95 | 4.64 | 0.17 | 0.47 |
| verylow | mosh | 5.25 | 5.11 | 1.07 | 0.57 | 3.92 |
| slow64k | rsh (UDP) | 6.51 | 17.25 | 16.67 | 0.26 | 1.25 |
| slow64k | rsh (TCP) | 5.19 | 4.73 | 4.80 | 0.16 | 1.17 |
| slow64k | OpenSSH | 12.51 | 7.00 | 7.67 | 0.07 | 0.28 |
| slow64k | ET | 10.64 | 4.64 | 4.79 | 0.17 | 0.47 |
| slow64k | mosh | 5.21 | 4.93 | 1.00 | 0.21 | 4.40 |
| mobile | rsh (UDP) | 5.33 | 4.58 | 4.13 | 0.68 | 1.77 |
| mobile | rsh (TCP) | 6.01 | 3.62 | 4.67 | 0.67 | 1.83 |
| mobile | OpenSSH | 13.90 | 6.09 | 6.32 | 0.09 | 0.31 |
| mobile | ET | 16.14 | 7.67 | 7.60 | 0.29 | 0.46 |
| mobile | mosh | 5.63 | 5.30 | 0.98 | 0.95 | 4.56 |
| badmobile | rsh (UDP) | 6.15 | 5.28 | 4.33 | 0.38 | 1.49 |
| badmobile | rsh (TCP) | 6.08 | 4.46 | 4.82 | 0.34 | 1.44 |
| badmobile | OpenSSH | 18.24 | 11.04 | 11.87 | 0.07 | 0.27 |
| badmobile | ET | 17.63 | 7.97 | 7.82 | 0.16 | 0.42 |
| badmobile | mosh | 5.54 | 5.44 | 1.11 | 0.53 | 4.42 |
| highlat | rsh (UDP) | 5.60 | 5.06 | 1.02 | 2.00 | 2.25 |
| highlat | rsh (TCP) | 5.71 | 2.19 | 2.18 | 1.90 | 2.23 |
| highlat | OpenSSH | 12.89 | 3.70 | 2.54 | 0.22 | 0.23 |
| highlat | ET | 18.61 | 4.28 | 2.63 | 0.29 | 0.41 |
| highlat | mosh | 5.25 | 5.06 | 1.12 | 0.41 | 2.69 |
| lossy | rsh (UDP) | 11.40 | 10.28 | 1.11 | 1.99 | 2.49 |
| lossy | rsh (TCP) | 9.44 | 4.27 | 4.10 | 1.13 | 2.25 |
| lossy | OpenSSH | 16.57 | 7.03 | 4.31 | 0.09 | 0.45 |
| lossy | ET | 18.01 | 6.99 | 3.36 | 0.19 | 0.42 |
| lossy | mosh | 6.52 | 6.14 | 0.52 | 1.02 | 3.36 |

### Coding agent TUI

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 0.17 | 1.00 | 1.00 | 0.97 | 1.54 |
| lan | rsh (TCP) | 0.19 | 1.02 | 1.01 | 0.86 | 1.38 |
| lan | OpenSSH | 3.79 | 1.58 | 1.25 | 0.13 | 0.15 |
| lan | ET | 3.75 | 1.27 | 1.02 | 0.34 | 0.42 |
| lan | mosh | 0.36 | 1.00 | 0.20 | 0.59 | 2.01 |
| wan | rsh (UDP) | 0.17 | 1.00 | 1.00 | 0.94 | 1.45 |
| wan | rsh (TCP) | 0.19 | 1.01 | 1.00 | 0.96 | 1.39 |
| wan | OpenSSH | 3.84 | 2.35 | 1.48 | 0.17 | 0.20 |
| wan | ET | 3.82 | 2.01 | 1.66 | 0.27 | 0.37 |
| wan | mosh | 0.37 | 0.99 | 0.49 | 0.32 | 1.72 |
| mid5 | rsh (UDP) | 0.17 | 1.00 | 1.00 | 0.92 | 1.44 |
| mid5 | rsh (TCP) | 0.19 | 1.01 | 1.00 | 0.82 | 1.41 |
| mid5 | OpenSSH | 3.85 | 2.41 | 1.61 | 0.24 | 0.18 |
| mid5 | ET | 3.84 | 2.07 | 1.74 | 0.33 | 0.35 |
| mid5 | mosh | 0.37 | 0.99 | 0.48 | 0.28 | 1.56 |
| lowbw | rsh (UDP) | 0.17 | 1.03 | 1.01 | 0.90 | 1.40 |
| lowbw | rsh (TCP) | 0.19 | 1.00 | 1.00 | 0.72 | 1.13 |
| lowbw | OpenSSH | 4.45 | 1.95 | 1.79 | 0.12 | 0.18 |
| lowbw | ET | 3.86 | 1.50 | 1.27 | 0.23 | 0.36 |
| lowbw | mosh | 0.36 | 0.99 | 0.49 | 0.31 | 1.75 |
| verylow | rsh (UDP) | 0.17 | 1.03 | 1.01 | 1.16 | 1.78 |
| verylow | rsh (TCP) | 0.20 | 1.05 | 1.03 | 2.41 | 3.17 |
| verylow | OpenSSH | 3.29 | 1.48 | 1.62 | 0.08 | 0.48 |
| verylow | ET | 3.08 | 1.16 | 1.12 | 0.26 | 0.56 |
| verylow | mosh | 0.36 | 1.03 | 0.51 | 0.38 | 2.17 |
| slow64k | rsh (UDP) | 0.18 | 1.01 | 1.00 | 0.91 | 1.61 |
| slow64k | rsh (TCP) | 0.21 | 1.14 | 1.01 | 0.67 | 1.18 |
| slow64k | OpenSSH | 3.00 | 2.34 | 2.50 | 0.04 | 0.40 |
| slow64k | ET | 2.84 | 1.12 | 1.15 | 0.21 | 0.57 |
| slow64k | mosh | 0.37 | 1.00 | 0.51 | 0.34 | 2.67 |
| mobile | rsh (UDP) | 0.32 | 1.89 | 1.00 | 1.06 | 1.72 |
| mobile | rsh (TCP) | 0.25 | 1.33 | 1.18 | 0.77 | 1.31 |
| mobile | OpenSSH | 7.43 | 3.57 | 3.97 | 0.11 | 0.81 |
| mobile | ET | 7.23 | 3.12 | 2.71 | 0.25 | 0.52 |
| mobile | mosh | 0.36 | 1.01 | 0.81 | 0.20 | 2.04 |
| badmobile | rsh (UDP) | 0.36 | 2.11 | 1.05 | 1.19 | 2.03 |
| badmobile | rsh (TCP) | 0.39 | 1.90 | 1.62 | 0.57 | 1.65 |
| badmobile | OpenSSH | 6.44 | 3.42 | 3.00 | 0.08 | 0.64 |
| badmobile | ET | 5.10 | 2.27 | 2.12 | 0.23 | 0.54 |
| badmobile | mosh | 0.56 | 1.53 | 1.21 | 0.14 | 2.23 |
| highlat | rsh (UDP) | 0.17 | 1.01 | 0.99 | 1.02 | 1.56 |
| highlat | rsh (TCP) | 0.20 | 1.02 | 1.01 | 0.75 | 1.17 |
| highlat | OpenSSH | 3.87 | 2.37 | 1.42 | 0.17 | 0.17 |
| highlat | ET | 4.23 | 2.22 | 1.83 | 0.32 | 0.42 |
| highlat | mosh | 0.41 | 1.18 | 1.14 | 0.16 | 1.78 |
| lossy | rsh (UDP) | 0.30 | 1.79 | 0.99 | 1.19 | 1.96 |
| lossy | rsh (TCP) | 0.25 | 1.36 | 1.22 | 1.03 | 1.99 |
| lossy | OpenSSH | 10.32 | 4.63 | 2.59 | 0.09 | 0.26 |
| lossy | ET | 7.36 | 3.08 | 1.96 | 0.24 | 0.43 |
| lossy | mosh | 0.37 | 0.99 | 0.48 | 0.33 | 2.00 |

## 6. Resident memory

![Median client and server RSS while rendering](docs/bench/v0.4.2/memory.svg)

Per-link RSS for each scene is in sections 1–3. The chart pools the render samples across links and scenes.

### Ten simultaneous sessions

![Combined client and server RSS for ten idle sessions](docs/bench/v0.4.2/memory-sessions.svg)

| Tool | Runs | All clients MiB | Server MiB | Idle packets in/s | Idle packets out/s |
| --- | --- | --- | --- | --- | --- |
| rsh (UDP) | 2 | 20.61 | 10.03 | 2.00 | 2.00 |
| rsh (TCP) | 2 | 26.75 | 10.85 | 2.00 | 4.00 |
| OpenSSH | 2 | 73.75 | 148.54 | 0.00 | 0.00 |
| ET | 2 | 163.37 | 35.65 | 6.65 | 7.35 |
| mosh | 2 | 143.74 | 98.03 | 3.25 | 3.50 |

Each shell prints 3,000 lines, then becomes quiet. Packet rates are totals for the container's ten sessions. Both rsh transports have ten-session observations.

## 7. Connection and key echo

![Connection time in echo jobs](docs/bench/v0.4.2/connect.svg)

![Key echo latency](docs/bench/v0.4.2/echo.svg)

| Link | Tool | Echo runs | Connect s | Echo ms | Echo max ms | Packets in/key | Packets out/key |
| --- | --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 2/2 | 0.011 | 5.9 | 10.9 | 1.1 | 2.2 |
| lan | rsh (TCP) | 2/2 | 1.215 | 6.2 | 13.8 | 3.3 | 2.2 |
| lan | OpenSSH | 2/2 | 0.146 | 13.1 | 30.1 | 15.9 | 15.9 |
| lan | ET | 1/2 | 0.153 | 8.1 | 11.9 | 2.2 | 3.0 |
| lan | mosh | 2/2 | 0.270 | 16.8 | 21.0 | 2.3 | 2.2 |
| wan | rsh (UDP) | 2/2 | 0.320 | 8.0 | 106.5 | 1.1 | 2.4 |
| wan | rsh (TCP) | 2/2 | 1.831 | 6.4 | 103.0 | 3.3 | 2.3 |
| wan | OpenSSH | 2/2 | 1.399 | 117.4 | 129.9 | 21.4 | 23.1 |
| wan | ET | 2/2 | 1.901 | 107.8 | 113.7 | 1.4 | 2.6 |
| wan | mosh | 2/2 | 1.658 | 6.8 | 120.7 | 2.3 | 2.8 |
| mid5 | rsh (UDP) | 2/2 | 0.325 | 6.6 | 107.6 | 1.1 | 2.4 |
| mid5 | rsh (TCP) | 2/2 | 1.826 | 5.7 | 104.8 | 3.3 | 2.4 |
| mid5 | OpenSSH | 2/2 | 1.397 | 119.0 | 129.5 | 20.9 | 22.6 |
| mid5 | ET | 2/2 | 1.929 | 108.5 | 114.9 | 1.1 | 2.3 |
| mid5 | mosh | 2/2 | 1.587 | 6.7 | 122.0 | 2.3 | 2.8 |
| lowbw | rsh (UDP) | 2/2 | 0.320 | 6.0 | 105.9 | 1.2 | 2.4 |
| lowbw | rsh (TCP) | 2/2 | 1.841 | 6.0 | 105.7 | 3.3 | 2.4 |
| lowbw | OpenSSH | 2/2 | 1.431 | 118.4 | 127.7 | 20.7 | 22.1 |
| lowbw | ET | 2/2 | 1.972 | 108.2 | 113.3 | 1.2 | 2.4 |
| lowbw | mosh | 2/2 | 1.796 | 7.9 | 122.8 | 2.3 | 2.7 |
| verylow | rsh (UDP) | 2/2 | 0.357 | 5.8 | 117.4 | 2.0 | 2.6 |
| verylow | rsh (TCP) | 2/2 | 1.873 | 6.0 | 114.2 | 3.4 | 2.6 |
| verylow | OpenSSH | 2/2 | 1.580 | 122.2 | 133.8 | 20.6 | 22.1 |
| verylow | ET | 2/2 | 2.106 | 109.4 | 115.8 | 1.2 | 2.4 |
| verylow | mosh | 2/2 | 1.941 | 6.8 | 127.5 | 2.7 | 2.7 |
| slow64k | rsh (UDP) | 2/2 | 0.500 | 5.6 | 125.3 | 1.4 | 2.4 |
| slow64k | rsh (TCP) | 2/2 | 2.021 | 4.3 | 138.8 | 3.8 | 2.8 |
| slow64k | OpenSSH | 2/2 | 2.133 | 127.4 | 143.1 | 21.1 | 21.7 |
| slow64k | ET | 2/2 | 2.699 | 118.5 | 123.2 | 1.2 | 2.5 |
| slow64k | mosh | 2/2 | 2.543 | 6.2 | 142.6 | 2.3 | 2.1 |
| mobile | rsh (UDP) | 2/2 | 0.633 | 6.5 | 209.7 | 1.7 | 2.3 |
| mobile | rsh (TCP) | 2/2 | 2.782 | 6.7 | 213.2 | 3.3 | 2.5 |
| mobile | OpenSSH | 2/2 | 2.827 | 225.9 | 340.1 | 23.9 | 24.7 |
| mobile | ET | 2/2 | 3.724 | 209.1 | 420.9 | 1.9 | 2.7 |
| mobile | mosh | 2/2 | 3.432 | 9.2 | 307.6 | 2.2 | 2.5 |
| badmobile | rsh (UDP) | 2/2 | 1.256 | 5.4 | 411.6 | 2.2 | 2.4 |
| badmobile | rsh (TCP) | 2/2 | 3.573 | 5.7 | 410.1 | 3.8 | 2.7 |
| badmobile | OpenSSH | 2/2 | 5.170 | 508.9 | 1171.7 | 33.5 | 35.0 |
| badmobile | ET | 2/2 | 7.208 | 409.0 | 413.6 | 1.1 | 2.3 |
| badmobile | mosh | 2/2 | 6.063 | 6.4 | 1048.4 | 1.6 | 1.9 |
| highlat | rsh (UDP) | 2/2 | 0.921 | 7.5 | 306.4 | 1.3 | 2.4 |
| highlat | rsh (TCP) | 2/2 | 3.038 | 7.3 | 304.8 | 3.2 | 3.1 |
| highlat | OpenSSH | 2/2 | 3.821 | 320.5 | 330.1 | 30.3 | 31.9 |
| highlat | ET | 2/2 | 5.343 | 307.4 | 314.4 | 1.0 | 2.2 |
| highlat | mosh | 2/2 | 4.210 | 7.8 | 394.0 | 1.8 | 2.2 |
| lossy | rsh (UDP) | 2/2 | 0.318 | 6.0 | 111.2 | 1.6 | 2.4 |
| lossy | rsh (TCP) | 2/2 | 2.037 | 5.7 | 104.8 | 3.5 | 2.6 |
| lossy | OpenSSH | 2/2 | 1.386 | 128.3 | 256.0 | 21.1 | 22.2 |
| lossy | ET | 2/2 | 2.087 | 108.0 | 111.0 | 1.1 | 2.3 |
| lossy | mosh | 2/2 | 1.809 | 8.9 | 121.8 | 2.2 | 2.8 |

Ten keys per run. Echo includes predictive local output for mosh/rsh. Connection times come from these same echo jobs, including their startup path; they are not a new dedicated cold-install test.

## 8. Bulk output

![Time until the prompt returns after seq 1 100000](docs/bench/v0.4.2/flood.svg)

| Link | Tool | Completed | Completion s | 30 s timeouts | Errors | Terminal bytes |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 2/2 | 0.04 | 0 | 0 | 1556 |
| lan | rsh (TCP) | 2/2 | 0.04 | 0 | 0 | 1550 |
| lan | OpenSSH | 2/2 | 0.04 | 0 | 0 | 688960 |
| lan | ET | 2/2 | 0.07 | 0 | 0 | 688960 |
| lan | mosh | 2/2 | 0.06 | 0 | 0 | 934 |
| wan | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1976 |
| wan | rsh (TCP) | 2/2 | 0.14 | 0 | 0 | 1726 |
| wan | OpenSSH | 2/2 | 0.59 | 0 | 0 | 688960 |
| wan | ET | 2/2 | 0.93 | 0 | 0 | 688960 |
| wan | mosh | 2/2 | 0.22 | 0 | 0 | 455 |
| mid5 | rsh (UDP) | 2/2 | 0.14 | 0 | 0 | 1740 |
| mid5 | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1987 |
| mid5 | OpenSSH | 2/2 | 1.37 | 0 | 0 | 688960 |
| mid5 | ET | 2/2 | 1.46 | 0 | 0 | 688960 |
| mid5 | mosh | 2/2 | 0.21 | 0 | 0 | 562 |
| lowbw | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1832 |
| lowbw | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1977 |
| lowbw | OpenSSH | 2/2 | 6.04 | 0 | 0 | 688960 |
| lowbw | ET | 2/2 | 5.95 | 0 | 0 | 688960 |
| lowbw | mosh | 2/2 | 0.22 | 0 | 0 | 475 |
| verylow | rsh (UDP) | 2/2 | 0.16 | 0 | 0 | 1982 |
| verylow | rsh (TCP) | 2/2 | 0.16 | 0 | 0 | 2101 |
| verylow | OpenSSH | 2/2 | 23.16 | 0 | 0 | 688960 |
| verylow | ET | 2/2 | 23.23 | 0 | 0 | 688960 |
| verylow | mosh | 2/2 | 0.20 | 0 | 0 | 578 |
| slow64k | rsh (UDP) | 2/2 | 0.27 | 0 | 0 | 2394 |
| slow64k | rsh (TCP) | 2/2 | 0.29 | 0 | 0 | 2318 |
| slow64k | OpenSSH | 0/2 | — | 2 | 0 | 210250 |
| slow64k | ET | 0/2 | — | 2 | 0 | 210667 |
| slow64k | mosh | 2/2 | 0.25 | 0 | 0 | 533 |
| mobile | rsh (UDP) | 2/2 | 0.25 | 0 | 0 | 1960 |
| mobile | rsh (TCP) | 2/2 | 0.26 | 0 | 0 | 1849 |
| mobile | OpenSSH | 2/2 | 11.88 | 0 | 0 | 688960 |
| mobile | ET | 2/2 | 11.55 | 0 | 0 | 688960 |
| mobile | mosh | 2/2 | 0.33 | 0 | 0 | 490 |
| badmobile | rsh (UDP) | 2/2 | 0.47 | 0 | 0 | 2292 |
| badmobile | rsh (TCP) | 2/2 | 0.56 | 0 | 0 | 1520 |
| badmobile | OpenSSH | 2/2 | 24.96 | 0 | 0 | 688960 |
| badmobile | ET | 2/2 | 23.88 | 0 | 0 | 688960 |
| badmobile | mosh | 2/2 | 0.73 | 0 | 0 | 513 |
| highlat | rsh (UDP) | 2/2 | 0.35 | 0 | 0 | 2195 |
| highlat | rsh (TCP) | 2/2 | 0.35 | 0 | 0 | 1983 |
| highlat | OpenSSH | 2/2 | 1.47 | 0 | 0 | 688960 |
| highlat | ET | 2/2 | 2.29 | 0 | 0 | 688960 |
| highlat | mosh | 2/2 | 0.50 | 0 | 0 | 502 |
| lossy | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1750 |
| lossy | rsh (TCP) | 2/2 | 0.35 | 0 | 0 | 1970 |
| lossy | OpenSSH | 2/2 | 5.19 | 0 | 0 | 688960 |
| lossy | ET | 2/2 | 1.28 | 0 | 0 | 688960 |
| lossy | mosh | 2/2 | 0.20 | 0 | 0 | 510 |

Completion is the marker after `seq 1 100000`, watched for 30 s. When a case is mixed, completion time covers only completed runs; the counts remain explicit. mosh and rsh may skip intermediate output, so prompt recovery does not imply delivery of the complete byte stream.

## 9. Link changes

Each scene runs two seconds on the first link and eight seconds after the change. FPS before/after is medianed; post-change lows pool only post-change inter-frame gaps. Adaptation is the first whole-second bucket reaching 90% of that tool's own settled FPS, not time to recover 60 FPS.

### Dashboard

![Dashboard FPS and lows after each link change](docs/bench/v0.4.2/switch-dashboard.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 55.6 | 56.2 | 36.2 | 47.6 | 64 | 1.0 |
| wan → verylow | rsh (TCP) | 2/2 | 58.5 | 55.5 | 21.5 | 45.9 | 64 | 1.0 |
| wan → verylow | OpenSSH | 2/2 | 57.6 | 4.1 | 1.8 | 1.9 | 3818 | 1.5 |
| wan → verylow | ET | 2/2 | 54.5 | 5.0 | 1.8 | 4.2 | 3746 | 1.5 |
| wan → verylow | mosh | 2/2 | 18.6 | 15.7 | 14.1 | 14.8 | 84 | 0.0 |
| lan → highlat | rsh (UDP) | 2/2 | 58.9 | 57.5 | 46.1 | 50.0 | 152 | 1.0 |
| lan → highlat | rsh (TCP) | 2/2 | 58.9 | 57.5 | 42.0 | 49.0 | 152 | 1.0 |
| lan → highlat | OpenSSH | 2/2 | 59.0 | 50.5 | 5.4 | 47.4 | 152 | 2.0 |
| lan → highlat | ET | 2/2 | 54.4 | 54.0 | 18.9 | 49.8 | 152 | 1.5 |
| lan → highlat | mosh | 2/2 | 45.8 | 9.9 | 6.5 | 6.5 | 160 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 59.0 | 59.3 | 46.7 | 50.8 | 55 | 0.0 |
| lan → lowbw | rsh (TCP) | 2/2 | 59.3 | 59.8 | 48.1 | 51.5 | 54 | 0.0 |
| lan → lowbw | OpenSSH | 2/2 | 58.9 | 8.8 | 2.4 | 3.0 | 2125 | 0.0 |
| lan → lowbw | ET | 2/2 | 58.7 | 5.8 | 1.9 | 1.9 | 1828 | 0.0 |
| lan → lowbw | mosh | 2/2 | 45.6 | 21.5 | 17.1 | 17.4 | 66 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 58.7 | 52.8 | 14.5 | 46.7 | 152 | 1.5 |
| lowbw → highlat | rsh (TCP) | 2/2 | 53.8 | 25.9 | 4.6 | 5.9 | 153 | 2.0 |
| lowbw → highlat | OpenSSH | 2/2 | 23.1 | 11.3 | 3.6 | 3.6 | 3136 | 1.0 |
| lowbw → highlat | ET | 2/2 | 23.6 | 6.7 | 3.3 | 3.3 | 2248 | 2.0 |
| lowbw → highlat | mosh | 2/2 | 17.9 | 7.7 | 6.4 | 6.5 | 162 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 58.8 | 57.5 | 42.9 | 50.8 | 52 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 54.0 | 36.0 | 6.6 | 11.9 | 54 | 2.0 |
| highlat → lossy | OpenSSH | 2/2 | 50.4 | 27.4 | 6.1 | 8.4 | 254 | 0.0 |
| highlat → lossy | ET | 2/2 | 30.6 | 31.9 | 6.3 | 9.8 | 63 | 0.0 |
| highlat → lossy | mosh | 2/2 | 6.6 | 14.6 | 6.5 | 9.0 | 60 | 3.0 |

### Random screen

![Random screen FPS and lows after each link change](docs/bench/v0.4.2/switch-random.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 58.7 | 3.6 | 0.8 | 2.0 | 216 | 4.0 |
| wan → verylow | rsh (TCP) | 2/2 | 52.2 | 5.4 | 3.5 | 5.6 | 352 | 1.5 |
| wan → verylow | OpenSSH | 2/2 | 54.5 | 0.2 | — | — | 7549 | — |
| wan → verylow | ET | 2/2 | 49.4 | 0.2 | — | — | 7819 | — |
| wan → verylow | mosh | 2/2 | 18.6 | 5.3 | 3.9 | 4.0 | 953 | 1.0 |
| lan → highlat | rsh (UDP) | 2/2 | 59.0 | 56.8 | 39.8 | 48.3 | 154 | 1.0 |
| lan → highlat | rsh (TCP) | 2/2 | 59.0 | 47.3 | 3.8 | 44.4 | 154 | 2.0 |
| lan → highlat | OpenSSH | 2/2 | 59.2 | 49.7 | 3.8 | 48.1 | 152 | 2.0 |
| lan → highlat | ET | 2/2 | 59.1 | 50.6 | 4.6 | 49.5 | 152 | 2.0 |
| lan → highlat | mosh | 2/2 | 45.6 | 10.0 | 6.4 | 6.5 | 160 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 58.3 | 23.8 | 19.0 | 21.0 | 98 | 1.0 |
| lan → lowbw | rsh (TCP) | 2/2 | 59.0 | 23.9 | 9.7 | 20.4 | 136 | 1.0 |
| lan → lowbw | OpenSSH | 2/2 | 59.1 | 6.0 | 1.8 | 2.6 | 2648 | 0.0 |
| lan → lowbw | ET | 2/2 | 59.1 | 4.2 | 1.8 | 1.9 | 2246 | 0.0 |
| lan → lowbw | mosh | 2/2 | 45.7 | 13.7 | 7.2 | 8.9 | 109 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 24.6 | 54.1 | 42.2 | 47.2 | 154 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 23.2 | 9.4 | 2.3 | 3.3 | 212 | 3.0 |
| lowbw → highlat | OpenSSH | 2/2 | 9.9 | 7.2 | 3.3 | 3.4 | 3868 | 1.5 |
| lowbw → highlat | ET | 2/2 | 10.2 | 6.5 | 3.3 | 3.4 | 2246 | 1.0 |
| lowbw → highlat | mosh | 2/2 | 16.6 | 7.4 | 6.4 | 6.5 | 161 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 55.7 | 54.8 | 33.9 | 47.8 | 54 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 30.4 | 23.7 | 3.7 | 6.9 | 59 | 1.5 |
| highlat → lossy | OpenSSH | 2/2 | 41.1 | 18.4 | 4.9 | 7.4 | 341 | 0.0 |
| highlat → lossy | ET | 2/2 | 9.6 | 13.8 | 2.4 | 3.2 | 2899 | 1.0 |
| highlat → lossy | mosh | 2/2 | 6.7 | 11.9 | 2.4 | 4.8 | 62 | 4.5 |

### Coding agent TUI

![Coding agent TUI FPS and lows after each link change](docs/bench/v0.4.2/switch-agent.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 58.2 | 56.3 | 26.9 | 45.7 | 58 | 1.0 |
| wan → verylow | rsh (TCP) | 2/2 | 58.4 | 55.6 | 24.8 | 45.9 | 58 | 1.0 |
| wan → verylow | OpenSSH | 2/2 | 56.8 | 3.9 | 1.8 | 1.8 | 3296 | 1.0 |
| wan → verylow | ET | 2/2 | 57.1 | 5.8 | 4.2 | 4.2 | 3920 | 1.0 |
| wan → verylow | mosh | 2/2 | 18.4 | 17.2 | 13.8 | 15.2 | 72 | 0.0 |
| lan → highlat | rsh (UDP) | 2/2 | 58.5 | 57.6 | 46.9 | 50.3 | 152 | 1.0 |
| lan → highlat | rsh (TCP) | 2/2 | 59.1 | 57.7 | 44.4 | 50.3 | 152 | 1.0 |
| lan → highlat | OpenSSH | 2/2 | 59.2 | 51.8 | 30.8 | 48.1 | 151 | 2.0 |
| lan → highlat | ET | 2/2 | 59.1 | 50.2 | 4.1 | 48.5 | 152 | 2.0 |
| lan → highlat | mosh | 2/2 | 45.2 | 9.9 | 6.5 | 6.5 | 161 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 58.9 | 58.9 | 43.9 | 49.3 | 54 | 0.5 |
| lan → lowbw | rsh (TCP) | 2/2 | 59.0 | 59.7 | 46.5 | 49.8 | 54 | 0.0 |
| lan → lowbw | OpenSSH | 2/2 | 59.3 | 7.2 | 1.8 | 2.0 | 1950 | 0.0 |
| lan → lowbw | ET | 2/2 | 59.2 | 5.9 | 1.9 | 1.9 | 1842 | 0.0 |
| lan → lowbw | mosh | 2/2 | 44.3 | 22.0 | 17.2 | 17.7 | 64 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 57.0 | 57.1 | 45.9 | 50.0 | 152 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 58.8 | 30.1 | 6.3 | 8.9 | 155 | 1.5 |
| lowbw → highlat | OpenSSH | 2/2 | 39.4 | 9.1 | 3.4 | 3.7 | 1941 | 1.0 |
| lowbw → highlat | ET | 2/2 | 39.5 | 8.6 | 3.3 | 4.6 | 2128 | 2.0 |
| lowbw → highlat | mosh | 2/2 | 18.1 | 7.7 | 6.3 | 6.5 | 161 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 58.5 | 57.1 | 45.5 | 49.0 | 52 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 53.2 | 40.1 | 6.6 | 12.7 | 54 | 2.5 |
| highlat → lossy | OpenSSH | 2/2 | 57.0 | 30.8 | 6.5 | 9.7 | 60 | 0.5 |
| highlat → lossy | ET | 2/2 | 36.6 | 30.2 | 5.8 | 9.6 | 64 | 0.0 |
| highlat → lossy | mosh | 2/2 | 6.6 | 14.4 | 6.2 | 9.3 | 60 | 3.5 |

## 10. Outage, roaming, reattachment and UDP block

Two runs each on RTT 100 ms. Outage is five seconds; roaming is watched for eight seconds. Reattachment restarts the client. UDP-block connection is watched for 15 seconds.

![Recovery and connection times for connectivity events](docs/bench/v0.4.2/events.svg)

| Event | Tool | Observed | Time s | Same shell | Errors |
| --- | --- | --- | --- | --- | --- |
| After 5 s outage | rsh (UDP) | 2/2 | 0.09 | — | 0 |
| After 5 s outage | rsh (TCP) | 2/2 | 2.26 | — | 0 |
| After 5 s outage | OpenSSH | 2/2 | 5.17 | — | 0 |
| After 5 s outage | ET | 2/2 | 5.05 | — | 0 |
| After 5 s outage | mosh | 2/2 | 1.03 | — | 0 |
| After IP change | rsh (UDP) | 2/2 | 2.33 | — | 0 |
| After IP change | rsh (TCP) | 2/2 | 6.98 | — | 0 |
| After IP change | OpenSSH | 0/2 | — | — | 0 |
| After IP change | ET | 0/2 | — | — | 0 |
| After IP change | mosh | 2/2 | 3.13 | — | 0 |
| Client restart | rsh (UDP) | 2/2 | 0.55 | 2/2 | 0 |
| Client restart | rsh (TCP) | 2/2 | 2.06 | 2/2 | 0 |
| Client restart | OpenSSH | 2/2 | 1.62 | 0/2 | 0 |
| Client restart | ET | 2/2 | 2.13 | 0/2 | 0 |
| Client restart | mosh | 2/2 | 1.91 | 0/2 | 0 |
| UDP silently blocked | rsh (UDP) | 2/2 | 1.84 | — | 0 |
| UDP silently blocked | rsh (TCP) | 2/2 | 1.84 | — | 0 |
| UDP silently blocked | OpenSSH | 2/2 | 1.38 | — | 0 |
| UDP silently blocked | ET | 2/2 | 1.92 | — | 0 |
| UDP silently blocked | mosh | 0/2 | — | — | 2 |

Restart time alone does not establish session continuity: see Same shell. A missing roaming response within eight seconds is a censored observation, not a measured infinite recovery time. UDP-block mosh failures are retained, consistent with its UDP-only transport.

## 11. Moving network

Each scene runs for 60 seconds with two shared 30-second delay/rate/outage
cycles. There are two evaluations per cohort. Four sessions run concurrently
in 100×30 workload PTYs; the 403×32 virtual viewer is continuously drained.
One cohort uses rsh UDP and another rsh TCP alongside SSH, ET and mosh.
All moving tools use the same 400×200 pyte header observer with leaky-bucket
catch-up burst filtering at the target 60 FPS cap.
Shared tools are kept separate across cohorts. Moving is descriptive and is not pooled with static results. Replay application
skew is recorded; exact global timing fidelity is not assumed.
Loss fractions here describe intervals of complete outage, not independent
per-packet random loss. No GPU presentation or radio-network claim follows.

![Moving UDP cohort FPS and lows](docs/bench/v0.4.2/moving.svg)

| Cohort | Evaluation | Scene | Tool | Avg FPS | 1% low | 5% low | Age ms | Maxgap ms | Scene RX MiB | Client RSS MiB | Server RSS MiB | End marker |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| UDP | 0 | Dashboard | OpenSSH | 18.73 | 2.09 | 6.76 | 206 | 1232 | 13.23 | 8.09 | 20.25 | seen |
| UDP | 0 | Dashboard | ET | 9.22 | 1.46 | 6.94 | 52 | 33393 | 17.45 | 24.76 | 47.18 | seen |
| UDP | 0 | Dashboard | mosh | 14.70 | 2.90 | 5.38 | 58 | 1072 | 0.60 | 14.36 | 19.62 | seen |
| UDP | 0 | Dashboard | rsh (UDP) | 35.30 | 3.65 | 14.49 | 49 | 1447 | 1.07 | 3.67 | 6.24 | seen |
| UDP | 0 | Random screen | OpenSSH | 9.00 | 1.74 | 4.22 | 53 | 19614 | 9.34 | 5.87 | 15.36 | seen |
| UDP | 0 | Random screen | ET | 16.63 | 3.27 | 9.90 | 3142 | 14089 | 128.12 | 39.43 | 94.69 | not seen |
| UDP | 0 | Random screen | mosh | 13.02 | 2.86 | 3.89 | 69 | 740 | 4.23 | 10.58 | 17.51 | seen |
| UDP | 0 | Random screen | rsh (UDP) | 27.73 | 2.51 | 9.62 | 57 | 1446 | 10.46 | 3.99 | 6.26 | seen |
| UDP | 0 | Coding agent TUI | OpenSSH | 26.85 | 4.59 | 14.29 | 114 | 9115 | 11.56 | 4.38 | 11.26 | seen |
| UDP | 0 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 124.41 | 61.77 | 422.48 | not seen |
| UDP | 0 | Coding agent TUI | mosh | 14.63 | 2.23 | 5.92 | 57 | 2143 | 0.34 | 9.52 | 16.70 | seen |
| UDP | 0 | Coding agent TUI | rsh (UDP) | 44.03 | 8.13 | 30.30 | 54 | 2090 | 0.66 | 4.05 | 6.07 | seen |
| UDP | 1 | Dashboard | OpenSSH | 16.02 | 2.56 | 9.71 | 703 | 14878 | 12.53 | 8.33 | 18.73 | seen |
| UDP | 1 | Dashboard | ET | 10.15 | 2.10 | 8.20 | 55 | 28211 | 18.12 | 22.57 | 494.07 | seen |
| UDP | 1 | Dashboard | mosh | 14.68 | 2.65 | 5.92 | 58 | 1985 | 0.61 | 14.37 | 27.43 | seen |
| UDP | 1 | Dashboard | rsh (UDP) | 33.77 | 4.35 | 13.51 | 50 | 1132 | 1.00 | 3.66 | 6.25 | seen |
| UDP | 1 | Random screen | OpenSSH | 13.95 | 0.97 | 5.24 | 1069 | 5989 | 17.13 | 7.71 | 18.66 | seen |
| UDP | 1 | Random screen | ET | 9.67 | 2.11 | 9.80 | 68 | 30941 | 127.36 | 60.93 | 521.55 | not seen |
| UDP | 1 | Random screen | mosh | 12.92 | 2.89 | 3.89 | 69 | 1358 | 4.23 | 14.21 | 27.37 | seen |
| UDP | 1 | Random screen | rsh (UDP) | 28.67 | 2.44 | 10.75 | 57 | 2112 | 10.48 | 3.97 | 6.00 | seen |
| UDP | 1 | Coding agent TUI | OpenSSH | 32.05 | 3.57 | 17.24 | 235 | 4828 | 13.45 | 4.89 | 10.75 | seen |
| UDP | 1 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 130.11 | 52.96 | 574.76 | not seen |
| UDP | 1 | Coding agent TUI | mosh | 14.20 | 2.08 | 6.10 | 56 | 2122 | 0.34 | 9.26 | 25.39 | seen |
| UDP | 1 | Coding agent TUI | rsh (UDP) | 36.67 | 4.65 | 14.71 | 48 | 1907 | 0.55 | 4.02 | 5.80 | seen |

UDP cohort maximum replay application skew: 5.14ms.

![Moving TCP cohort FPS and lows](docs/bench/v0.4.2/moving-tcp.svg)

| Cohort | Evaluation | Scene | Tool | Avg FPS | 1% low | 5% low | Age ms | Maxgap ms | Scene RX MiB | Client RSS MiB | Server RSS MiB | End marker |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| TCP | 0 | Dashboard | OpenSSH | 19.60 | 1.78 | 7.19 | 234 | 2187 | 13.22 | 8.11 | 19.67 | seen |
| TCP | 0 | Dashboard | ET | 19.62 | 2.82 | 10.00 | 302 | 13652 | 18.08 | 17.99 | 595.87 | seen |
| TCP | 0 | Dashboard | mosh | 14.57 | 3.36 | 5.71 | 58 | 2077 | 0.60 | 14.16 | 35.83 | seen |
| TCP | 0 | Dashboard | rsh (TCP) | 25.75 | 2.89 | 8.85 | 47 | 3280 | 0.67 | 2.81 | 5.78 | seen |
| TCP | 0 | Random screen | OpenSSH | 9.72 | 0.96 | 2.68 | 55 | 8881 | 9.50 | 7.32 | 19.67 | seen |
| TCP | 0 | Random screen | ET | 14.47 | 1.27 | 5.38 | 4104 | 6902 | 20.34 | 39.80 | 615.30 | seen |
| TCP | 0 | Random screen | mosh | 13.05 | 2.91 | 3.82 | 69 | 754 | 4.23 | 12.73 | 35.48 | seen |
| TCP | 0 | Random screen | rsh (TCP) | 19.45 | 2.00 | 5.85 | 63 | 1483 | 7.07 | 3.05 | 5.88 | seen |
| TCP | 0 | Coding agent TUI | OpenSSH | 19.02 | 9.80 | 17.54 | 57 | 23366 | 7.05 | 4.20 | 12.80 | seen |
| TCP | 0 | Coding agent TUI | ET | 29.83 | 3.61 | 14.49 | 377 | 7740 | 13.42 | 36.39 | 627.90 | seen |
| TCP | 0 | Coding agent TUI | mosh | 14.48 | 2.53 | 6.06 | 57 | 2139 | 0.33 | 9.82 | 34.48 | seen |
| TCP | 0 | Coding agent TUI | rsh (TCP) | 28.47 | 3.85 | 10.42 | 48 | 1324 | 0.39 | 2.92 | 5.48 | seen |
| TCP | 1 | Dashboard | OpenSSH | 19.45 | 1.76 | 8.47 | 318 | 3985 | 12.91 | 7.82 | 19.51 | seen |
| TCP | 1 | Dashboard | ET | 10.03 | 1.77 | 7.14 | 55 | 27576 | 16.05 | 22.70 | 640.71 | seen |
| TCP | 1 | Dashboard | mosh | 14.78 | 2.60 | 5.59 | 58 | 1081 | 0.61 | 14.55 | 45.45 | seen |
| TCP | 1 | Dashboard | rsh (TCP) | 28.03 | 2.61 | 11.36 | 49 | 1882 | 0.74 | 2.75 | 5.78 | seen |
| TCP | 1 | Random screen | OpenSSH | 11.68 | 1.47 | 5.29 | 917 | 16398 | 13.27 | 7.27 | 19.51 | seen |
| TCP | 1 | Random screen | ET | 12.38 | 2.49 | 8.55 | 2017 | 9249 | 128.78 | 63.61 | 707.12 | not seen |
| TCP | 1 | Random screen | mosh | 12.80 | 2.89 | 3.79 | 69 | 1360 | 4.16 | 12.89 | 44.95 | seen |
| TCP | 1 | Random screen | rsh (TCP) | 18.27 | 2.07 | 6.29 | 69 | 2485 | 6.49 | 2.77 | 5.86 | seen |
| TCP | 1 | Coding agent TUI | OpenSSH | 27.38 | 5.21 | 16.39 | 120 | 6064 | 12.85 | 7.52 | 19.46 | seen |
| TCP | 1 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 130.22 | 62.98 | 732.20 | not seen |
| TCP | 1 | Coding agent TUI | mosh | 14.23 | 2.08 | 5.75 | 56 | 2040 | 0.34 | 11.90 | 43.56 | seen |
| TCP | 1 | Coding agent TUI | rsh (TCP) | 28.33 | 3.73 | 9.17 | 47 | 1223 | 0.38 | 2.46 | 5.58 | seen |

TCP cohort maximum replay application skew: 10.16ms.

Scene RX includes warmup/drain outside the common FPS window, so it is
not a 60-second RX rate. Moving RSS is the larger of midpoint/end samples,
not peak RSS; static RSS uses the midpoint sample. Buffered catch-up bursts
arriving faster than the target cadence are excluded from FPS and capped at
the requested 60 FPS ceiling. Sparse lows remain missing.
The end-marker column preserves clients that did not show the scene end within
the 120-second drain limit; that drain is outside the FPS window.

## Collection failures and limitations

| Source | Test | Link | Scene | Tool | Iteration | Error |
| --- | --- | --- | --- | --- | --- | --- |
| full-suite | udpblock | wan | — | mosh | 0 | no prompt |
| full-suite | udpblock | wan | — | mosh | 1 | no prompt |
| full-suite | echo | lan | — | ET | 1 | no prompt |
| full-suite | render | badmobile | agent | rsh (TCP) | 1 | no prompt |

Static render jobs: 299/300 measured; switch jobs: 150/150 measured. All tests use the same full batch. Collection failures: 4; expected mosh UDP-block no-prompt cases: 2. No failed job was silently converted to a numeric result.

Results cover synthetic isolated paths on one shared host, not fairness with cross traffic, real radio traces, independent hardware replications or statistical confidence intervals. Static nominal loss percentages do not guarantee equal realized drops across protocols. High average FPS can coexist with worse tails; compare the average and percentile columns separately. No universal win or non-regression claim is made.

## Data and reproduction

| Source run | Jobs | Used for | Original SHA-256 |
| --- | --- | --- | --- |
| full-suite.json | 700 | echo, flood, outage, reattach, render, roam, sessions, switch, udpblock | 5523ca5f8825d63c3f4aafe513610d5c32b1803168130a9346a5c11ddc1bffc3 |

The [static snapshot](docs/bench/data/v0.4.2/static.json) contains the complete
batch, options, frame gaps, resource samples and errors. Separate moving
[UDP](docs/bench/data/v0.4.2/moving-udp.json) and
[TCP](docs/bench/data/v0.4.2/moving-tcp.json) snapshots retain both evaluations,
per-scene results, windows, scene counters and network replay traces.
The [environment manifest](docs/bench/data/v0.4.2/environment.json) records
host/VM configuration, package and executable identities, source/harness hashes
and actual test commands. No older comparison supplies values to this report.

Regenerate this report, the README tables and every linked chart from the
committed snapshots:

```sh
python3 benchmark/lab/report.py
```

Collect the full static workload with four jobs and two evaluations:

```sh
scripts/dist.sh
python3 benchmark/harness/run.py build
python3 benchmark/lab/lab.py run --tools ssh,et,mosh,rsh,rsh-tcp \
  --tests render,switch,echo,flood,outage,roam,reattach,udpblock,sessions \
  --nets lan,wan,lowbw,mid5,verylow,slow64k,highlat,lossy,mobile,badmobile \
  --switches lan:highlat,lan:lowbw,lowbw:highlat,highlat:lossy,wan:verylow \
  --scenes compress,bandwidth,agent --fps 60 --duration 8 --iterations 2 \
  --sessions 10 --session-iterations 2 --cols 100 --rows 30 --parallel 4
```

For moving, run each transport cohort twice, with a 403×32 viewer producing
four 100×30 workload panes. The actual pane/source dimensions are recorded;
`--cols`/`--rows` alone do not set demo geometry.

```sh
python3 benchmark/lab/lab.py demo --tools ssh,et,mosh,rsh --events '' \
  --nets moving --scenes compress,bandwidth,agent --fps 60 --duration 60
python3 benchmark/lab/lab.py demo --tools ssh,et,mosh,rsh-tcp --events '' \
  --nets moving --scenes compress,bandwidth,agent --fps 60 --duration 60
```

## References

The [README references](README.md#references) connect sender/receiver mechanisms
to their research sources. These measurements come from the repository's
Docker/netem/terminal collectors.
