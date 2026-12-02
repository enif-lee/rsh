# Benchmark report

OpenSSH, Eternal Terminal (ET), mosh and rsh over UDP/TCP are compared on
isolated Docker server/client links. All tables and charts use the
[committed measurement snapshots](docs/bench/data/v0.4.3).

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
[environment manifest](docs/bench/data/v0.4.3/environment.json) records the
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


![Dashboard FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.3/fps-dashboard.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 60.0 | 60.0 | 47.8 | 52.1 | 2 | 167 | 3.16 | 5.94 |
| LAN | rsh (TCP) | 2/2 | 59.9 | 59.9 | 48.8 | 52.1 | 1 | 178 | 3.19 | 5.46 |
| LAN | OpenSSH | 2/2 | 60.0 | 60.0 | 47.6 | 51.3 | 1 | 2479 | 7.37 | 18.52 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 49.0 | 52.1 | 1 | 2440 | 18.11 | 14.93 |
| LAN | mosh | 2/2 | 46.0 | 46.0 | 37.7 | 41.0 | 10 | 234 | 14.97 | 10.38 |
| RTT 100 ms | rsh (UDP) | 2/2 | 58.2 | 58.2 | 35.8 | 46.3 | 53 | 164 | 3.17 | 5.57 |
| RTT 100 ms | rsh (TCP) | 2/2 | 59.9 | 59.9 | 44.8 | 49.5 | 52 | 178 | 3.24 | 5.61 |
| RTT 100 ms | OpenSSH | 2/2 | 59.7 | 59.7 | 43.9 | 48.8 | 52 | 2508 | 7.38 | 18.49 |
| RTT 100 ms | ET | 2/2 | 59.0 | 59.0 | 44.8 | 49.3 | 52 | 2466 | 17.35 | 14.92 |
| RTT 100 ms | mosh | 2/2 | 18.8 | 18.8 | 17.4 | 17.8 | 60 | 103 | 14.44 | 10.44 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 56.8 | 56.8 | 30.4 | 40.5 | 54 | 162 | 3.17 | 5.48 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.7 | 59.7 | 44.1 | 48.1 | 53 | 178 | 3.18 | 5.50 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 59.6 | 59.6 | 45.7 | 49.8 | 59 | 2507 | 7.38 | 18.48 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 59.3 | 59.3 | 43.3 | 48.5 | 60 | 2468 | 17.17 | 14.98 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.6 | 18.6 | 17.1 | 17.6 | 62 | 102 | 14.47 | 10.44 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.8 | 59.8 | 45.9 | 49.8 | 56 | 168 | 3.17 | 5.46 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.5 | 59.5 | 42.2 | 49.0 | 56 | 178 | 3.21 | 5.51 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 16.4 | 16.4 | 6.7 | 6.9 | 1751 | 977 | 7.62 | 19.31 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 18.9 | 18.9 | 6.4 | 7.5 | 1980 | 976 | 17.17 | 15.47 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 17.8 | 17.8 | 16.7 | 17.0 | 66 | 98 | 14.38 | 10.43 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.5 | 59.5 | 41.7 | 49.3 | 64 | 169 | 3.17 | 5.48 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.7 | 59.7 | 44.4 | 48.8 | 65 | 184 | 3.19 | 5.97 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 6.0 | 6.0 | 4.2 | 5.1 | 3772 | 248 | 7.39 | 19.49 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 6.2 | 6.2 | 3.5 | 4.2 | 3828 | 250 | 18.04 | 14.18 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 15.6 | 15.6 | 14.3 | 14.8 | 83 | 88 | 14.38 | 10.40 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 15.6 | 15.6 | 10.7 | 12.1 | 117 | 58 | 3.18 | 5.58 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 15.1 | 15.1 | 4.9 | 12.2 | 194 | 64 | 3.20 | 5.57 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 1.4 | 1.4 | 1.0 | 1.0 | 4120 | 61 | 7.38 | 19.33 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 1.6 | 1.6 | 1.0 | 1.1 | 4539 | 61 | 16.48 | 14.08 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 10.2 | 10.2 | 6.9 | 8.2 | 155 | 59 | 14.44 | 10.55 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 56.4 | 56.4 | 37.3 | 50.3 | 109 | 281 | 3.29 | 6.01 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 43.7 | 43.7 | 3.6 | 25.0 | 110 | 167 | 3.28 | 5.52 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 8.5 | 8.5 | 2.5 | 3.5 | 2839 | 499 | 7.44 | 19.48 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 9.5 | 9.5 | 1.0 | 3.8 | 3276 | 498 | 17.78 | 14.76 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 9.1 | 9.1 | 8.0 | 8.9 | 121 | 48 | 14.37 | 10.37 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 24.8 | 24.8 | 1.2 | 18.5 | 218 | 155 | 3.39 | 5.60 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 17.5 | 17.5 | 1.7 | 3.7 | 266 | 118 | 3.32 | 5.58 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 3.1 | 3.1 | 3.9 | 4.5 | 2159 | 248 | 7.38 | 19.31 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 3.4 | 3.4 | 0.6 | 1.6 | 3126 | 250 | 17.35 | 14.41 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.5 | 4.5 | 1.6 | 4.6 | 236 | 26 | 14.43 | 10.28 |
| RTT 300 ms | rsh (UDP) | 2/2 | 59.3 | 59.3 | 40.3 | 48.1 | 153 | 166 | 3.20 | 5.51 |
| RTT 300 ms | rsh (TCP) | 2/2 | 58.6 | 58.6 | 42.0 | 48.1 | 152 | 178 | 3.21 | 5.50 |
| RTT 300 ms | OpenSSH | 2/2 | 57.7 | 57.7 | 23.0 | 46.7 | 152 | 2500 | 7.45 | 18.49 |
| RTT 300 ms | ET | 2/2 | 48.5 | 48.5 | 3.7 | 48.3 | 152 | 2461 | 15.94 | 15.65 |
| RTT 300 ms | mosh | 2/2 | 6.5 | 6.5 | 6.4 | 6.4 | 160 | 36 | 14.41 | 10.29 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 58.7 | 58.7 | 43.7 | 47.8 | 53 | 328 | 3.28 | 5.93 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 46.9 | 46.9 | 6.9 | 29.5 | 54 | 173 | 3.21 | 5.81 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 11.5 | 11.5 | 3.7 | 4.9 | 1482 | 1320 | 7.53 | 19.45 |
| 2% loss · RTT 100 ms | ET | 2/2 | 20.8 | 20.8 | 4.8 | 7.5 | 402 | 1627 | 18.19 | 15.33 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 17.4 | 17.4 | 3.7 | 17.7 | 60 | 102 | 14.43 | 10.63 |

## 2. Random full-screen rendering

Every cell changes each frame. This workload compresses less effectively
and exposes a different bandwidth and frame-gap tradeoff than the dashboard.


![Random-screen FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.3/fps-random.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 59.7 | 59.7 | 44.8 | 49.8 | 2 | 2668 | 3.24 | 5.53 |
| LAN | rsh (TCP) | 2/2 | 59.8 | 59.8 | 45.9 | 49.3 | 3 | 2600 | 3.24 | 5.90 |
| LAN | OpenSSH | 2/2 | 60.0 | 60.0 | 48.8 | 52.4 | 1 | 5784 | 7.38 | 18.49 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 49.3 | 52.4 | 1 | 5718 | 17.47 | 17.13 |
| LAN | mosh | 2/2 | 46.1 | 46.1 | 37.6 | 40.8 | 11 | 2004 | 15.06 | 10.47 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.0 | 59.0 | 32.1 | 46.3 | 54 | 2685 | 3.22 | 5.67 |
| RTT 100 ms | rsh (TCP) | 2/2 | 57.4 | 57.4 | 30.1 | 45.7 | 54 | 2602 | 3.29 | 5.57 |
| RTT 100 ms | OpenSSH | 2/2 | 58.6 | 58.6 | 32.1 | 48.5 | 52 | 5796 | 7.46 | 18.51 |
| RTT 100 ms | ET | 2/2 | 56.9 | 56.9 | 11.4 | 48.1 | 52 | 5732 | 17.28 | 16.67 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.2 | 17.7 | 62 | 815 | 14.46 | 10.44 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 57.2 | 57.2 | 29.0 | 44.1 | 63 | 2650 | 3.20 | 5.67 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 57.0 | 57.0 | 28.1 | 43.9 | 64 | 2604 | 3.25 | 5.67 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 49.8 | 49.8 | 36.2 | 41.0 | 773 | 4848 | 7.39 | 18.56 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 45.0 | 45.0 | 23.9 | 27.9 | 832 | 4801 | 18.10 | 17.40 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 17.7 | 17.7 | 16.1 | 16.6 | 70 | 766 | 14.61 | 10.45 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 24.4 | 24.4 | 20.3 | 21.4 | 100 | 937 | 3.20 | 5.64 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 24.4 | 24.4 | 13.2 | 20.4 | 120 | 944 | 3.22 | 5.66 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 8.2 | 8.2 | 5.9 | 6.3 | 2960 | 978 | 7.40 | 19.67 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 8.7 | 8.7 | 4.9 | 5.9 | 3084 | 978 | 17.64 | 15.19 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 16.2 | 16.2 | 14.9 | 15.3 | 106 | 702 | 14.59 | 10.44 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 6.4 | 6.4 | 5.5 | 5.7 | 218 | 243 | 3.16 | 5.70 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 6.2 | 6.2 | 5.9 | 6.0 | 339 | 251 | 3.24 | 5.97 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 2.2 | 2.2 | 1.2 | 1.4 | 3364 | 250 | 7.37 | 19.57 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 2.2 | 2.2 | 1.3 | 1.5 | 3418 | 248 | 18.10 | 14.77 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 5.6 | 5.6 | 3.9 | 4.0 | 474 | 240 | 15.13 | 10.91 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 1.3 | 1.3 | 1.1 | 1.1 | 608 | 63 | 3.15 | 5.62 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 1.4 | 1.4 | 1.0 | 1.0 | 1274 | 60 | 3.19 | 6.22 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 0.6 | 0.6 | — | — | 3891 | 62 | 7.37 | 19.51 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 0.6 | 0.6 | — | — | 4664 | 61 | 17.21 | 13.89 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 1.5 | 1.5 | 1.5 | 1.5 | 3974 | 64 | 14.89 | 13.00 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 9.7 | 9.7 | 2.9 | 3.6 | 192 | 436 | 3.52 | 5.66 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 10.2 | 10.2 | 2.8 | 3.9 | 237 | 443 | 3.20 | 5.65 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 2.9 | 2.9 | 0.4 | 0.6 | 3843 | 501 | 7.51 | 19.54 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 3.8 | 3.8 | 0.9 | 1.2 | 4014 | 502 | 17.76 | 14.22 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 6.8 | 6.8 | 2.0 | 2.6 | 199 | 334 | 14.49 | 10.70 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 4.7 | 4.7 | 0.6 | 1.6 | 370 | 210 | 3.35 | 5.65 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 2.9 | 2.9 | 0.7 | 0.8 | 876 | 212 | 3.48 | 6.17 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 1.6 | 1.6 | 0.5 | 0.6 | 4277 | 248 | 7.47 | 19.55 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 2.0 | 2.0 | 1.0 | 1.2 | 4216 | 237 | 17.24 | 14.25 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.1 | 4.1 | 1.5 | 4.4 | 384 | 185 | 14.34 | 10.44 |
| RTT 300 ms | rsh (UDP) | 2/2 | 56.8 | 56.8 | 30.7 | 45.2 | 154 | 2620 | 3.22 | 5.71 |
| RTT 300 ms | rsh (TCP) | 2/2 | 51.2 | 51.2 | 12.1 | 41.5 | 154 | 2368 | 3.31 | 5.75 |
| RTT 300 ms | OpenSSH | 2/2 | 54.9 | 54.9 | 12.4 | 43.5 | 152 | 5798 | 7.79 | 18.68 |
| RTT 300 ms | ET | 2/2 | 44.6 | 44.6 | 3.6 | 46.3 | 152 | 5736 | 16.23 | 16.76 |
| RTT 300 ms | mosh | 2/2 | 6.6 | 6.6 | 6.3 | 6.4 | 160 | 283 | 14.32 | 10.21 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 55.7 | 55.7 | 26.0 | 42.9 | 54 | 5150 | 3.65 | 5.92 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 14.1 | 14.1 | 3.2 | 4.9 | 76 | 1008 | 3.41 | 6.36 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 14.1 | 14.1 | 3.9 | 6.2 | 954 | 2154 | 7.63 | 19.49 |
| 2% loss · RTT 100 ms | ET | 2/2 | 11.5 | 11.5 | 3.2 | 4.9 | 1046 | 2192 | 18.19 | 16.74 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 15.5 | 15.5 | 3.7 | 6.4 | 62 | 794 | 14.59 | 10.80 |

## 3. Coding agent TUI rendering & network efficiency

The `agent` profile models an Ink-based coding assistant (Claude Code style):
synchronized redraws of the active response block, 24-bit RGB syntax-highlighted
code, scrolling diff hunks, and a dynamic spinner/prompt/status footer. Because
rsh hashes unchanged rows, scrolls moved transcript regions in place, and jumps
across unchanged columns (`CHA`) to patch only modified cells before `zstream`
compression, wire traffic drops by an order of magnitude compared with byte-stream
transports while sustaining full frame rate.


![Coding agent TUI FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.3/fps-agent.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 59.7 | 59.7 | 46.7 | 51.8 | 1 | 84 | 3.12 | 5.78 |
| LAN | rsh (TCP) | 2/2 | 59.9 | 59.9 | 46.3 | 51.5 | 1 | 93 | 3.14 | 5.53 |
| LAN | OpenSSH | 2/2 | 60.0 | 60.0 | 49.5 | 51.3 | 1 | 1863 | 7.38 | 18.47 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 48.5 | 52.1 | 1 | 1842 | 18.06 | 15.22 |
| LAN | mosh | 2/2 | 45.5 | 45.5 | 35.8 | 38.0 | 10 | 132 | 15.26 | 10.40 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.7 | 59.7 | 43.3 | 48.8 | 52 | 83 | 3.13 | 5.51 |
| RTT 100 ms | rsh (TCP) | 2/2 | 59.8 | 59.8 | 45.2 | 48.1 | 52 | 94 | 3.15 | 5.41 |
| RTT 100 ms | OpenSSH | 2/2 | 59.9 | 59.9 | 45.0 | 48.3 | 52 | 1884 | 7.37 | 18.50 |
| RTT 100 ms | ET | 2/2 | 59.6 | 59.6 | 44.8 | 49.8 | 52 | 1860 | 17.14 | 14.54 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.4 | 17.8 | 60 | 58 | 14.75 | 10.43 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.6 | 59.6 | 44.2 | 48.3 | 52 | 82 | 3.12 | 5.51 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.8 | 59.8 | 44.2 | 48.1 | 52 | 93 | 3.15 | 5.46 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 59.6 | 59.6 | 42.2 | 49.3 | 58 | 1890 | 7.37 | 18.48 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 59.3 | 59.3 | 40.7 | 49.0 | 58 | 1862 | 18.07 | 15.14 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.7 | 18.7 | 17.1 | 17.5 | 60 | 56 | 14.77 | 10.52 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.9 | 59.9 | 46.5 | 49.8 | 53 | 84 | 3.12 | 5.56 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.9 | 59.9 | 46.7 | 49.8 | 53 | 93 | 3.14 | 5.44 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 26.8 | 26.8 | 6.9 | 7.7 | 1054 | 978 | 7.37 | 18.80 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 31.6 | 31.6 | 16.0 | 19.5 | 1240 | 978 | 17.50 | 14.82 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.4 | 18.4 | 16.9 | 17.3 | 64 | 54 | 14.74 | 10.43 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.2 | 59.2 | 39.7 | 50.0 | 58 | 83 | 3.13 | 5.83 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.2 | 59.2 | 40.3 | 49.0 | 58 | 94 | 3.14 | 5.96 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 8.6 | 8.6 | 1.6 | 5.3 | 2652 | 250 | 7.47 | 19.30 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 9.8 | 9.8 | 5.3 | 7.0 | 3118 | 249 | 17.66 | 14.06 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 17.1 | 17.1 | 13.6 | 14.8 | 72 | 48 | 14.75 | 10.42 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 43.5 | 43.5 | 15.8 | 38.8 | 116 | 63 | 3.13 | 5.86 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 35.3 | 35.3 | 11.9 | 23.5 | 160 | 62 | 3.14 | 5.52 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 2.5 | 2.5 | 1.6 | 1.8 | 3667 | 61 | 7.37 | 19.34 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 2.8 | 2.8 | 1.8 | 1.8 | 4198 | 62 | 16.93 | 14.25 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 13.1 | 13.1 | 8.0 | 9.2 | 100 | 39 | 14.75 | 10.40 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 59.5 | 59.5 | 44.2 | 49.8 | 105 | 156 | 3.14 | 5.57 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 47.2 | 47.2 | 5.0 | 35.2 | 106 | 88 | 3.15 | 5.46 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 13.2 | 13.2 | 3.3 | 3.8 | 2259 | 500 | 7.52 | 19.24 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 10.9 | 10.9 | 1.1 | 3.8 | 2065 | 497 | 18.13 | 14.79 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 9.4 | 9.4 | 8.7 | 8.9 | 116 | 28 | 14.75 | 10.40 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 56.7 | 56.7 | 31.7 | 47.8 | 208 | 160 | 3.15 | 6.03 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 25.8 | 25.8 | 2.1 | 7.0 | 212 | 78 | 3.17 | 5.41 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 6.8 | 6.8 | 1.6 | 1.9 | 2479 | 244 | 7.57 | 19.32 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 7.4 | 7.4 | 0.8 | 5.3 | 3463 | 246 | 17.24 | 14.46 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.3 | 4.3 | 1.2 | 4.4 | 226 | 20 | 14.77 | 10.51 |
| RTT 300 ms | rsh (UDP) | 2/2 | 59.0 | 59.0 | 33.7 | 48.3 | 152 | 82 | 3.15 | 5.58 |
| RTT 300 ms | rsh (TCP) | 2/2 | 58.6 | 58.6 | 41.0 | 48.1 | 152 | 94 | 3.14 | 5.89 |
| RTT 300 ms | OpenSSH | 2/2 | 59.5 | 59.5 | 43.5 | 48.3 | 151 | 1886 | 7.35 | 18.51 |
| RTT 300 ms | ET | 2/2 | 55.5 | 55.5 | 29.1 | 49.3 | 152 | 1862 | 15.62 | 13.96 |
| RTT 300 ms | mosh | 2/2 | 6.5 | 6.5 | 6.3 | 6.4 | 160 | 22 | 14.76 | 10.28 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 57.5 | 57.5 | 37.0 | 48.1 | 52 | 161 | 3.14 | 6.24 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 40.4 | 40.4 | 6.6 | 16.7 | 54 | 81 | 3.16 | 6.22 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 22.3 | 22.3 | 4.9 | 8.3 | 76 | 1460 | 7.68 | 18.67 |
| 2% loss · RTT 100 ms | ET | 2/2 | 20.4 | 20.4 | 4.5 | 5.5 | 627 | 1182 | 16.94 | 15.07 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 17.9 | 17.9 | 6.2 | 17.1 | 60 | 56 | 14.79 | 10.57 |

### Coding agent network efficiency vs OpenSSH, ET and mosh

For `RX vs SSH` and `RX vs ET`, ratios are `other / rsh` using unrounded median
interface bitrates (note that on bandwidth-capped links where SSH/ET saturate
the bottleneck at lower FPS, per-frame efficiency `KiB/frame` reflects the true
per-update payload ratio). Compared with mosh, `KiB/frame` compares wire bytes
spent per displayed update because mosh caps its frame cadence on high-RTT links.


![Coding agent TUI received KiB per displayed frame](docs/bench/v0.4.3/network-agent.svg)

![Coding agent TUI inbound and outbound packets per displayed frame](docs/bench/v0.4.3/packets-agent.svg)

| Link | rsh RX kbit/s | SSH RX kbit/s | ET RX kbit/s | mosh RX kbit/s | RX vs SSH | RX vs ET | rsh KiB/frame | KiB/frame vs SSH / ET / mosh |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | **84** | 1863 | 1842 | 132 | **22.18×** | **21.93×** | **0.17** | 22.07× / 21.82× / 2.06× |
| RTT 100 ms | **83** | 1884 | 1860 | 58 | **22.70×** | **22.41×** | **0.17** | 22.63× / 22.45× / 2.19× |
| 5 Mbit/s · RTT 100 ms | **82** | 1890 | 1862 | 56 | **23.04×** | **22.71×** | **0.17** | 23.06× / 22.85× / 2.20× |
| 1 Mbit/s · RTT 100 ms | **84** | 978 | 978 | 54 | **11.71×** | **11.72×** | **0.17** | 26.22× / 22.21× / 2.11× |
| 256 kbit/s · RTT 100 ms | **83** | 250 | 249 | 48 | **3.01×** | **3.00×** | **0.17** | 20.68× / 18.11× / 2.00× |
| 64 kbit/s · RTT 100 ms | **63** | 61 | 62 | 39 | **0.97×** | **0.98×** | **0.18** | 16.83× / 15.46× / 2.05× |
| 512 kbit/s · RTT 200 ms · 1% loss | **156** | 500 | 497 | 28 | **3.21×** | **3.19×** | **0.32** | 15.99× / 18.30× / 1.12× |
| 256 kbit/s · RTT 400 ms · 2% loss | **160** | 244 | 246 | 20 | **1.52×** | **1.54×** | **0.35** | 14.15× / 12.82× / 1.64× |
| RTT 300 ms | **82** | 1886 | 1862 | 22 | **22.85×** | **22.57×** | **0.17** | 22.64× / 23.97× / 2.35× |
| 2% loss · RTT 100 ms | **161** | 1460 | 1182 | 56 | **9.07×** | **7.34×** | **0.34** | 23.40× / 24.38× / 1.11× |

## 4. Frame age

![Dashboard median frame age by link and transport](docs/bench/v0.4.3/age.svg)

The rendering tables above include age for all scenes. The chart uses a log scale.

## 5. Network traffic and CPU

![Dashboard received KiB per displayed frame](docs/bench/v0.4.3/network.svg)

![Dashboard inbound and outbound packets per displayed frame](docs/bench/v0.4.3/packets.svg)

The render tables give RX kbit/s. Below: median per-run bytes/frame, packets/frame and CPU for each scene.

### Dashboard

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 0.34 | 1.00 | 1.00 | 2.74 | 2.98 |
| lan | rsh (TCP) | 0.36 | 1.00 | 1.00 | 2.27 | 2.46 |
| lan | OpenSSH | 5.04 | 2.17 | 1.28 | 0.23 | 0.28 |
| lan | ET | 4.96 | 1.49 | 1.02 | 0.41 | 0.51 |
| lan | mosh | 0.62 | 1.02 | 0.21 | 1.04 | 2.44 |
| wan | rsh (UDP) | 0.35 | 1.01 | 1.00 | 3.62 | 3.92 |
| wan | rsh (TCP) | 0.36 | 1.01 | 1.00 | 2.71 | 2.85 |
| wan | OpenSSH | 5.13 | 3.18 | 1.95 | 0.23 | 0.26 |
| wan | ET | 5.10 | 2.46 | 1.99 | 0.32 | 0.44 |
| wan | mosh | 0.67 | 1.01 | 0.49 | 0.58 | 2.12 |
| mid5 | rsh (UDP) | 0.35 | 1.01 | 1.01 | 3.31 | 3.60 |
| mid5 | rsh (TCP) | 0.36 | 1.01 | 1.01 | 3.10 | 3.29 |
| mid5 | OpenSSH | 5.13 | 3.12 | 1.97 | 0.32 | 0.26 |
| mid5 | ET | 5.08 | 2.53 | 1.95 | 0.41 | 0.43 |
| mid5 | mosh | 0.67 | 1.00 | 0.50 | 0.54 | 2.02 |
| lowbw | rsh (UDP) | 0.34 | 1.02 | 1.00 | 4.06 | 4.40 |
| lowbw | rsh (TCP) | 0.36 | 1.01 | 1.01 | 3.35 | 3.64 |
| lowbw | OpenSSH | 7.29 | 2.76 | 3.09 | 0.19 | 0.64 |
| lowbw | ET | 6.29 | 2.30 | 2.05 | 0.29 | 0.62 |
| lowbw | mosh | 0.67 | 1.01 | 0.50 | 0.59 | 2.34 |
| verylow | rsh (UDP) | 0.35 | 1.03 | 1.01 | 4.25 | 4.41 |
| verylow | rsh (TCP) | 0.38 | 1.21 | 1.00 | 4.00 | 4.22 |
| verylow | OpenSSH | 5.06 | 2.26 | 2.37 | 0.13 | 0.67 |
| verylow | ET | 4.96 | 1.99 | 1.79 | 0.35 | 0.68 |
| verylow | mosh | 0.69 | 1.06 | 0.54 | 0.74 | 2.92 |
| slow64k | rsh (UDP) | 0.46 | 1.06 | 1.02 | 1.88 | 2.09 |
| slow64k | rsh (TCP) | 0.52 | 1.43 | 1.03 | 1.51 | 2.54 |
| slow64k | OpenSSH | 5.32 | 3.75 | 3.68 | 0.05 | 0.63 |
| slow64k | ET | 4.81 | 2.23 | 2.24 | 0.42 | 0.81 |
| slow64k | mosh | 0.71 | 1.09 | 0.63 | 0.59 | 3.48 |
| mobile | rsh (UDP) | 0.61 | 1.78 | 1.02 | 4.15 | 4.55 |
| mobile | rsh (TCP) | 0.47 | 1.39 | 1.18 | 3.17 | 3.85 |
| mobile | OpenSSH | 8.11 | 3.67 | 3.62 | 0.16 | 0.71 |
| mobile | ET | 6.39 | 2.57 | 2.49 | 0.33 | 0.62 |
| mobile | mosh | 0.64 | 1.01 | 0.98 | 0.52 | 2.35 |
| badmobile | rsh (UDP) | 0.80 | 2.11 | 1.40 | 2.70 | 4.90 |
| badmobile | rsh (TCP) | 0.90 | 1.61 | 1.35 | 1.61 | 3.48 |
| badmobile | OpenSSH | 10.16 | 5.02 | 6.21 | 0.11 | 0.45 |
| badmobile | ET | 9.17 | 3.99 | 3.82 | 0.35 | 0.74 |
| badmobile | mosh | 0.70 | 1.00 | 0.99 | 0.29 | 2.90 |
| highlat | rsh (UDP) | 0.34 | 1.01 | 0.99 | 4.15 | 4.45 |
| highlat | rsh (TCP) | 0.37 | 1.01 | 1.00 | 3.08 | 3.28 |
| highlat | OpenSSH | 5.29 | 3.08 | 1.56 | 0.23 | 0.26 |
| highlat | ET | 6.20 | 2.85 | 2.07 | 0.32 | 0.43 |
| highlat | mosh | 0.68 | 0.99 | 0.98 | 0.27 | 1.97 |
| lossy | rsh (UDP) | 0.68 | 2.00 | 1.01 | 3.27 | 3.62 |
| lossy | rsh (TCP) | 0.45 | 1.32 | 1.15 | 2.37 | 2.84 |
| lossy | OpenSSH | 14.01 | 5.74 | 3.20 | 0.11 | 0.97 |
| lossy | ET | 10.23 | 4.22 | 2.36 | 0.26 | 0.47 |
| lossy | mosh | 0.72 | 1.12 | 0.55 | 0.54 | 2.12 |

### Random screen

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 5.46 | 4.90 | 1.03 | 2.24 | 2.27 |
| lan | rsh (TCP) | 5.31 | 1.05 | 2.05 | 2.27 | 2.27 |
| lan | OpenSSH | 11.77 | 3.17 | 1.82 | 0.19 | 0.24 |
| lan | ET | 11.63 | 1.82 | 1.77 | 0.40 | 0.47 |
| lan | mosh | 5.31 | 5.00 | 0.20 | 2.51 | 4.04 |
| wan | rsh (UDP) | 5.55 | 5.00 | 1.04 | 2.28 | 2.19 |
| wan | rsh (TCP) | 5.54 | 2.12 | 2.18 | 2.31 | 2.21 |
| wan | OpenSSH | 12.08 | 3.38 | 1.62 | 0.21 | 0.22 |
| wan | ET | 12.31 | 3.00 | 2.12 | 0.32 | 0.42 |
| wan | mosh | 5.26 | 4.96 | 0.50 | 1.12 | 3.16 |
| mid5 | rsh (UDP) | 5.65 | 5.10 | 2.11 | 2.44 | 2.22 |
| mid5 | rsh (TCP) | 5.58 | 2.54 | 3.59 | 2.54 | 2.32 |
| mid5 | OpenSSH | 11.88 | 4.48 | 4.16 | 0.41 | 0.26 |
| mid5 | ET | 13.02 | 4.88 | 4.20 | 0.39 | 0.40 |
| mid5 | mosh | 5.29 | 4.98 | 0.49 | 1.06 | 3.08 |
| lowbw | rsh (UDP) | 4.68 | 4.03 | 3.98 | 1.40 | 2.29 |
| lowbw | rsh (TCP) | 4.71 | 2.90 | 4.04 | 1.53 | 2.71 |
| lowbw | OpenSSH | 14.47 | 5.50 | 5.73 | 0.11 | 0.28 |
| lowbw | ET | 13.72 | 5.09 | 4.41 | 0.17 | 0.43 |
| lowbw | mosh | 5.29 | 4.99 | 0.50 | 1.23 | 3.63 |
| verylow | rsh (UDP) | 4.63 | 4.21 | 4.26 | 0.55 | 1.48 |
| verylow | rsh (TCP) | 4.94 | 4.48 | 4.94 | 0.60 | 1.59 |
| verylow | OpenSSH | 14.17 | 6.23 | 6.57 | 0.07 | 0.26 |
| verylow | ET | 13.54 | 5.37 | 4.92 | 0.20 | 0.49 |
| verylow | mosh | 5.22 | 4.96 | 0.99 | 0.61 | 3.98 |
| slow64k | rsh (UDP) | 5.95 | 14.52 | 14.30 | 0.32 | 1.25 |
| slow64k | rsh (TCP) | 5.06 | 6.01 | 5.42 | 0.18 | 1.21 |
| slow64k | OpenSSH | 12.61 | 7.58 | 7.67 | 0.08 | 0.26 |
| slow64k | ET | 11.52 | 5.49 | 5.23 | 0.31 | 0.63 |
| slow64k | mosh | 5.21 | 4.87 | 1.00 | 0.18 | 4.31 |
| mobile | rsh (UDP) | 5.49 | 4.74 | 4.18 | 0.83 | 1.85 |
| mobile | rsh (TCP) | 5.33 | 3.40 | 4.24 | 0.84 | 1.91 |
| mobile | OpenSSH | 21.79 | 9.60 | 10.09 | 0.08 | 0.26 |
| mobile | ET | 16.40 | 7.24 | 6.86 | 0.18 | 0.43 |
| mobile | mosh | 6.01 | 5.65 | 0.98 | 0.72 | 4.06 |
| badmobile | rsh (UDP) | 5.64 | 4.94 | 4.31 | 0.51 | 1.55 |
| badmobile | rsh (TCP) | 9.94 | 6.08 | 6.48 | 0.38 | 1.46 |
| badmobile | OpenSSH | 18.96 | 11.59 | 11.56 | 0.07 | 0.18 |
| badmobile | ET | 14.10 | 6.04 | 5.02 | 0.21 | 0.48 |
| badmobile | mosh | 5.55 | 5.27 | 1.03 | 0.54 | 4.44 |
| highlat | rsh (UDP) | 5.63 | 5.09 | 1.03 | 2.33 | 2.13 |
| highlat | rsh (TCP) | 5.65 | 2.17 | 2.21 | 2.25 | 2.25 |
| highlat | OpenSSH | 12.89 | 3.75 | 2.64 | 0.23 | 0.24 |
| highlat | ET | 15.72 | 3.40 | 2.50 | 0.32 | 0.43 |
| highlat | mosh | 5.23 | 5.05 | 1.11 | 0.44 | 2.72 |
| lossy | rsh (UDP) | 11.29 | 10.18 | 1.12 | 2.46 | 2.51 |
| lossy | rsh (TCP) | 8.69 | 4.48 | 4.35 | 1.02 | 2.18 |
| lossy | OpenSSH | 19.06 | 7.63 | 4.60 | 0.11 | 0.26 |
| lossy | ET | 23.22 | 8.73 | 5.11 | 0.21 | 0.43 |
| lossy | mosh | 6.26 | 5.90 | 0.50 | 1.04 | 3.59 |

### Coding agent TUI

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 0.17 | 1.02 | 1.01 | 1.23 | 1.58 |
| lan | rsh (TCP) | 0.19 | 1.00 | 1.00 | 1.21 | 1.44 |
| lan | OpenSSH | 3.79 | 1.58 | 1.26 | 0.14 | 0.17 |
| lan | ET | 3.75 | 1.24 | 1.02 | 0.38 | 0.47 |
| lan | mosh | 0.35 | 1.00 | 0.20 | 0.64 | 2.13 |
| wan | rsh (UDP) | 0.17 | 1.01 | 1.01 | 1.28 | 1.61 |
| wan | rsh (TCP) | 0.19 | 1.01 | 1.00 | 1.14 | 1.41 |
| wan | OpenSSH | 3.84 | 2.36 | 1.60 | 0.14 | 0.14 |
| wan | ET | 3.81 | 2.03 | 1.40 | 0.23 | 0.27 |
| wan | mosh | 0.37 | 0.99 | 0.48 | 0.33 | 1.93 |
| mid5 | rsh (UDP) | 0.17 | 1.00 | 1.00 | 1.09 | 1.39 |
| mid5 | rsh (TCP) | 0.19 | 1.01 | 1.00 | 1.02 | 1.26 |
| mid5 | OpenSSH | 3.87 | 2.43 | 1.67 | 0.28 | 0.21 |
| mid5 | ET | 3.83 | 2.07 | 1.57 | 0.39 | 0.42 |
| mid5 | mosh | 0.37 | 0.99 | 0.50 | 0.29 | 1.60 |
| lowbw | rsh (UDP) | 0.17 | 1.02 | 1.00 | 1.09 | 1.36 |
| lowbw | rsh (TCP) | 0.19 | 1.00 | 1.00 | 0.90 | 1.12 |
| lowbw | OpenSSH | 4.46 | 1.92 | 1.85 | 0.14 | 0.18 |
| lowbw | ET | 3.78 | 1.50 | 1.18 | 0.26 | 0.41 |
| lowbw | mosh | 0.36 | 0.99 | 0.49 | 0.35 | 1.84 |
| verylow | rsh (UDP) | 0.17 | 1.03 | 1.01 | 1.64 | 1.98 |
| verylow | rsh (TCP) | 0.19 | 1.04 | 1.02 | 1.45 | 1.67 |
| verylow | OpenSSH | 3.54 | 1.72 | 1.85 | 0.10 | 0.53 |
| verylow | ET | 3.10 | 1.21 | 1.09 | 0.33 | 0.67 |
| verylow | mosh | 0.34 | 1.00 | 0.49 | 0.45 | 2.44 |
| slow64k | rsh (UDP) | 0.18 | 1.02 | 1.01 | 1.26 | 1.86 |
| slow64k | rsh (TCP) | 0.22 | 1.17 | 1.00 | 0.95 | 1.33 |
| slow64k | OpenSSH | 2.98 | 2.14 | 2.22 | 0.04 | 0.53 |
| slow64k | ET | 2.74 | 1.07 | 1.11 | 0.32 | 0.71 |
| slow64k | mosh | 0.36 | 1.00 | 0.51 | 0.39 | 2.50 |
| mobile | rsh (UDP) | 0.32 | 1.91 | 0.99 | 1.57 | 2.16 |
| mobile | rsh (TCP) | 0.23 | 1.25 | 1.14 | 0.97 | 1.44 |
| mobile | OpenSSH | 5.11 | 2.34 | 2.33 | 0.12 | 0.46 |
| mobile | ET | 5.85 | 2.56 | 2.41 | 0.31 | 0.57 |
| mobile | mosh | 0.36 | 0.99 | 0.82 | 0.26 | 2.11 |
| badmobile | rsh (UDP) | 0.35 | 2.04 | 1.00 | 1.71 | 1.92 |
| badmobile | rsh (TCP) | 0.37 | 1.81 | 1.43 | 0.92 | 1.83 |
| badmobile | OpenSSH | 4.89 | 2.25 | 2.17 | 0.10 | 0.67 |
| badmobile | ET | 4.43 | 1.92 | 1.88 | 0.39 | 0.78 |
| badmobile | mosh | 0.57 | 1.57 | 1.19 | 0.15 | 2.19 |
| highlat | rsh (UDP) | 0.17 | 1.02 | 1.00 | 1.25 | 1.58 |
| highlat | rsh (TCP) | 0.19 | 1.02 | 1.01 | 0.89 | 1.12 |
| highlat | OpenSSH | 3.87 | 2.34 | 1.39 | 0.17 | 0.18 |
| highlat | ET | 4.10 | 2.16 | 1.68 | 0.34 | 0.44 |
| highlat | mosh | 0.40 | 1.15 | 1.14 | 0.17 | 1.80 |
| lossy | rsh (UDP) | 0.34 | 2.02 | 1.02 | 1.70 | 2.04 |
| lossy | rsh (TCP) | 0.24 | 1.30 | 1.17 | 1.04 | 1.65 |
| lossy | OpenSSH | 7.99 | 3.79 | 2.50 | 0.11 | 0.22 |
| lossy | ET | 8.33 | 3.35 | 2.07 | 0.27 | 0.43 |
| lossy | mosh | 0.38 | 1.01 | 0.48 | 0.38 | 2.34 |

## 6. Resident memory

![Median client and server RSS while rendering](docs/bench/v0.4.3/memory.svg)

Per-link RSS for each scene is in sections 1–3. The chart pools the render samples across links and scenes.

### Ten simultaneous sessions

![Combined client and server RSS for ten idle sessions](docs/bench/v0.4.3/memory-sessions.svg)

| Tool | Runs | All clients MiB | Server MiB | Idle packets in/s | Idle packets out/s |
| --- | --- | --- | --- | --- | --- |
| rsh (UDP) | 2 | 31.06 | 10.38 | 2.00 | 2.00 |
| rsh (TCP) | 2 | 31.11 | 10.19 | 2.00 | 4.00 |
| OpenSSH | 2 | 73.74 | 148.58 | 0.00 | 0.00 |
| ET | 2 | 171.43 | 36.03 | 7.15 | 7.85 |
| mosh | 2 | 144.43 | 98.08 | 3.20 | 3.50 |

Each shell prints 3,000 lines, then becomes quiet. Packet rates are totals for the container's ten sessions. Both rsh transports have ten-session observations.

## 7. Connection and key echo

![Connection time in echo jobs](docs/bench/v0.4.3/connect.svg)

![Key echo latency](docs/bench/v0.4.3/echo.svg)

| Link | Tool | Echo runs | Connect s | Echo ms | Echo max ms | Packets in/key | Packets out/key |
| --- | --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 2/2 | 0.010 | 5.8 | 9.4 | 1.1 | 2.2 |
| lan | rsh (TCP) | 2/2 | 1.216 | 4.7 | 8.0 | 3.3 | 2.2 |
| lan | OpenSSH | 2/2 | 0.145 | 19.7 | 26.1 | 16.1 | 16.1 |
| lan | ET | 2/2 | 0.154 | 6.9 | 11.7 | 2.2 | 3.0 |
| lan | mosh | 2/2 | 0.233 | 17.1 | 21.4 | 2.3 | 2.2 |
| wan | rsh (UDP) | 2/2 | 0.319 | 6.7 | 109.6 | 1.9 | 2.3 |
| wan | rsh (TCP) | 2/2 | 1.829 | 4.8 | 104.7 | 3.3 | 2.4 |
| wan | OpenSSH | 2/2 | 1.379 | 115.8 | 125.4 | 20.1 | 20.2 |
| wan | ET | 2/2 | 1.900 | 106.2 | 112.8 | 1.2 | 2.5 |
| wan | mosh | 2/2 | 1.736 | 7.0 | 121.7 | 2.3 | 2.8 |
| mid5 | rsh (UDP) | 2/2 | 0.330 | 5.3 | 105.4 | 1.1 | 2.4 |
| mid5 | rsh (TCP) | 2/2 | 1.841 | 4.2 | 105.3 | 3.3 | 2.4 |
| mid5 | OpenSSH | 2/2 | 1.405 | 119.7 | 130.4 | 21.2 | 22.9 |
| mid5 | ET | 2/2 | 1.950 | 107.2 | 111.9 | 1.1 | 2.3 |
| mid5 | mosh | 2/2 | 1.583 | 6.9 | 122.8 | 2.3 | 2.8 |
| lowbw | rsh (UDP) | 2/2 | 0.330 | 6.2 | 107.9 | 1.3 | 2.4 |
| lowbw | rsh (TCP) | 2/2 | 1.836 | 5.0 | 110.5 | 3.3 | 2.3 |
| lowbw | OpenSSH | 2/2 | 1.434 | 121.3 | 125.8 | 21.5 | 23.7 |
| lowbw | ET | 2/2 | 1.974 | 108.2 | 111.8 | 1.1 | 2.3 |
| lowbw | mosh | 2/2 | 1.636 | 7.3 | 118.8 | 2.3 | 2.6 |
| verylow | rsh (UDP) | 2/2 | 0.370 | 5.8 | 111.7 | 2.7 | 2.5 |
| verylow | rsh (TCP) | 2/2 | 1.877 | 5.7 | 112.3 | 3.4 | 2.6 |
| verylow | OpenSSH | 2/2 | 1.575 | 120.0 | 129.5 | 20.2 | 21.2 |
| verylow | ET | 2/2 | 2.111 | 108.9 | 125.1 | 1.6 | 2.7 |
| verylow | mosh | 2/2 | 1.786 | 7.1 | 123.0 | 2.3 | 2.5 |
| slow64k | rsh (UDP) | 2/2 | 0.503 | 7.1 | 126.3 | 1.3 | 2.3 |
| slow64k | rsh (TCP) | 2/2 | 2.064 | 5.5 | 138.3 | 4.5 | 2.9 |
| slow64k | OpenSSH | 2/2 | 2.151 | 128.0 | 139.4 | 22.3 | 22.5 |
| slow64k | ET | 2/2 | 2.723 | 118.6 | 123.2 | 1.2 | 2.5 |
| slow64k | mosh | 2/2 | 2.492 | 7.2 | 150.2 | 2.3 | 2.1 |
| mobile | rsh (UDP) | 2/2 | 0.634 | 7.0 | 207.4 | 1.5 | 2.2 |
| mobile | rsh (TCP) | 2/2 | 2.444 | 6.5 | 210.2 | 3.2 | 2.3 |
| mobile | OpenSSH | 2/2 | 2.689 | 220.5 | 305.4 | 27.0 | 28.3 |
| mobile | ET | 2/2 | 4.280 | 208.1 | 213.4 | 1.2 | 2.3 |
| mobile | mosh | 2/2 | 3.033 | 7.2 | 308.8 | 2.2 | 2.5 |
| badmobile | rsh (UDP) | 2/2 | 1.261 | 7.2 | 416.2 | 2.4 | 2.5 |
| badmobile | rsh (TCP) | 2/2 | 4.596 | 4.9 | 416.8 | 4.8 | 2.8 |
| badmobile | OpenSSH | 2/2 | 6.149 | 626.0 | 1011.1 | 29.4 | 36.5 |
| badmobile | ET | 2/2 | 8.822 | 413.6 | 793.8 | 1.1 | 2.2 |
| badmobile | mosh | 2/2 | 6.723 | 6.7 | 585.2 | 1.4 | 1.9 |
| highlat | rsh (UDP) | 2/2 | 0.931 | 6.8 | 304.0 | 1.2 | 2.5 |
| highlat | rsh (TCP) | 2/2 | 3.026 | 5.5 | 307.9 | 2.9 | 2.7 |
| highlat | OpenSSH | 2/2 | 3.795 | 319.1 | 333.6 | 29.9 | 32.3 |
| highlat | ET | 2/2 | 5.325 | 306.9 | 310.5 | 1.0 | 2.2 |
| highlat | mosh | 2/2 | 4.209 | 6.0 | 391.9 | 1.9 | 2.2 |
| lossy | rsh (UDP) | 2/2 | 0.317 | 3.8 | 105.8 | 1.8 | 2.5 |
| lossy | rsh (TCP) | 2/2 | 1.833 | 5.9 | 103.6 | 3.2 | 2.3 |
| lossy | OpenSSH | 2/2 | 2.042 | 130.6 | 225.2 | 21.3 | 25.6 |
| lossy | ET | 2/2 | 2.497 | 107.1 | 277.6 | 1.4 | 2.5 |
| lossy | mosh | 2/2 | 1.593 | 6.7 | 128.2 | 2.2 | 2.8 |

Ten keys per run. Echo includes predictive local output for mosh/rsh. Connection times come from these same echo jobs, including their startup path; they are not a new dedicated cold-install test.

## 8. Bulk output

![Time until the prompt returns after seq 1 100000](docs/bench/v0.4.3/flood.svg)

| Link | Tool | Completed | Completion s | 30 s timeouts | Errors | Terminal bytes |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 2/2 | 0.04 | 0 | 0 | 1776 |
| lan | rsh (TCP) | 2/2 | 0.04 | 0 | 0 | 1800 |
| lan | OpenSSH | 2/2 | 0.03 | 0 | 0 | 688960 |
| lan | ET | 2/2 | 0.08 | 0 | 0 | 688960 |
| lan | mosh | 2/2 | 0.06 | 0 | 0 | 722 |
| wan | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1974 |
| wan | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1974 |
| wan | OpenSSH | 2/2 | 0.58 | 0 | 0 | 688960 |
| wan | ET | 2/2 | 0.88 | 0 | 0 | 688960 |
| wan | mosh | 2/2 | 0.21 | 0 | 0 | 468 |
| mid5 | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1964 |
| mid5 | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 2191 |
| mid5 | OpenSSH | 2/2 | 1.39 | 0 | 0 | 688960 |
| mid5 | ET | 2/2 | 1.44 | 0 | 0 | 688960 |
| mid5 | mosh | 2/2 | 0.18 | 0 | 0 | 529 |
| lowbw | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1973 |
| lowbw | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 2176 |
| lowbw | OpenSSH | 2/2 | 5.99 | 0 | 0 | 688960 |
| lowbw | ET | 2/2 | 5.94 | 0 | 0 | 688960 |
| lowbw | mosh | 2/2 | 0.21 | 0 | 0 | 452 |
| verylow | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1970 |
| verylow | rsh (TCP) | 2/2 | 0.17 | 0 | 0 | 1828 |
| verylow | OpenSSH | 2/2 | 23.51 | 0 | 0 | 688960 |
| verylow | ET | 2/2 | 22.75 | 0 | 0 | 688960 |
| verylow | mosh | 2/2 | 0.19 | 0 | 0 | 454 |
| slow64k | rsh (UDP) | 2/2 | 0.27 | 0 | 0 | 2432 |
| slow64k | rsh (TCP) | 2/2 | 0.28 | 0 | 0 | 2232 |
| slow64k | OpenSSH | 0/2 | — | 2 | 0 | 205017 |
| slow64k | ET | 0/2 | — | 2 | 0 | 219850 |
| slow64k | mosh | 2/2 | 0.23 | 0 | 0 | 520 |
| mobile | rsh (UDP) | 2/2 | 0.26 | 0 | 0 | 2049 |
| mobile | rsh (TCP) | 2/2 | 0.25 | 0 | 0 | 1742 |
| mobile | OpenSSH | 2/2 | 11.74 | 0 | 0 | 688960 |
| mobile | ET | 2/2 | 12.55 | 0 | 0 | 688960 |
| mobile | mosh | 2/2 | 0.38 | 0 | 0 | 454 |
| badmobile | rsh (UDP) | 2/2 | 0.44 | 0 | 0 | 1520 |
| badmobile | rsh (TCP) | 2/2 | 0.71 | 0 | 0 | 2286 |
| badmobile | OpenSSH | 2/2 | 23.98 | 0 | 0 | 688960 |
| badmobile | ET | 2/2 | 23.34 | 0 | 0 | 688960 |
| badmobile | mosh | 2/2 | 0.64 | 0 | 0 | 456 |
| highlat | rsh (UDP) | 2/2 | 0.34 | 0 | 0 | 1957 |
| highlat | rsh (TCP) | 2/2 | 0.35 | 0 | 0 | 1806 |
| highlat | OpenSSH | 2/2 | 1.49 | 0 | 0 | 688960 |
| highlat | ET | 2/2 | 2.58 | 0 | 0 | 688960 |
| highlat | mosh | 2/2 | 0.48 | 0 | 0 | 598 |
| lossy | rsh (UDP) | 2/2 | 0.28 | 0 | 0 | 2184 |
| lossy | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1990 |
| lossy | OpenSSH | 2/2 | 3.30 | 0 | 0 | 688960 |
| lossy | ET | 2/2 | 1.55 | 0 | 0 | 688960 |
| lossy | mosh | 2/2 | 0.21 | 0 | 0 | 444 |

Completion is the marker after `seq 1 100000`, watched for 30 s. When a case is mixed, completion time covers only completed runs; the counts remain explicit. mosh and rsh may skip intermediate output, so prompt recovery does not imply delivery of the complete byte stream.

## 9. Link changes

Each scene runs two seconds on the first link and eight seconds after the change. FPS before/after is medianed; post-change lows pool only post-change inter-frame gaps. Adaptation is the first whole-second bucket reaching 90% of that tool's own settled FPS, not time to recover 60 FPS.

### Dashboard

![Dashboard FPS and lows after each link change](docs/bench/v0.4.3/switch-dashboard.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 58.2 | 56.3 | 36.0 | 47.6 | 64 | 1.0 |
| wan → verylow | rsh (TCP) | 2/2 | 58.4 | 57.4 | 33.9 | 47.6 | 65 | 1.0 |
| wan → verylow | OpenSSH | 2/2 | 57.3 | 3.7 | 1.6 | 1.8 | 3823 | 2.0 |
| wan → verylow | ET | 2/2 | 55.8 | 3.2 | 1.8 | 1.8 | 3753 | 2.0 |
| wan → verylow | mosh | 2/2 | 18.1 | 15.7 | 14.7 | 14.8 | 83 | 0.5 |
| lan → highlat | rsh (UDP) | 2/2 | 59.2 | 57.8 | 45.9 | 49.8 | 152 | 1.0 |
| lan → highlat | rsh (TCP) | 2/2 | 58.6 | 57.8 | 41.5 | 49.3 | 152 | 1.0 |
| lan → highlat | OpenSSH | 2/2 | 59.0 | 52.2 | 14.7 | 49.8 | 152 | 2.0 |
| lan → highlat | ET | 2/2 | 59.0 | 51.8 | 8.0 | 48.8 | 152 | 2.0 |
| lan → highlat | mosh | 2/2 | 45.6 | 10.3 | 6.4 | 6.5 | 161 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 58.9 | 59.2 | 42.2 | 49.8 | 56 | 0.0 |
| lan → lowbw | rsh (TCP) | 2/2 | 59.0 | 59.9 | 47.4 | 50.0 | 56 | 0.0 |
| lan → lowbw | OpenSSH | 2/2 | 59.2 | 8.1 | 1.9 | 2.1 | 1776 | 0.0 |
| lan → lowbw | ET | 2/2 | 58.8 | 6.0 | 1.9 | 1.9 | 1807 | 0.0 |
| lan → lowbw | mosh | 2/2 | 45.5 | 21.6 | 16.9 | 17.3 | 66 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 58.6 | 55.5 | 40.7 | 47.6 | 153 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 58.4 | 25.2 | 4.3 | 6.0 | 154 | 2.0 |
| lowbw → highlat | OpenSSH | 2/2 | 23.1 | 8.4 | 3.4 | 3.5 | 3174 | 1.0 |
| lowbw → highlat | ET | 2/2 | 23.6 | 7.0 | 3.3 | 3.3 | 2120 | 3.5 |
| lowbw → highlat | mosh | 2/2 | 17.8 | 7.6 | 6.4 | 6.5 | 160 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 58.4 | 57.7 | 45.9 | 49.0 | 53 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 54.4 | 34.5 | 5.2 | 9.6 | 55 | 1.5 |
| highlat → lossy | OpenSSH | 2/2 | 50.8 | 26.1 | 6.7 | 8.6 | 126 | 0.0 |
| highlat → lossy | ET | 2/2 | 18.4 | 29.6 | 5.8 | 7.9 | 64 | 0.0 |
| highlat → lossy | mosh | 2/2 | 6.7 | 13.1 | 2.3 | 8.0 | 62 | 4.0 |

### Random screen

![Random screen FPS and lows after each link change](docs/bench/v0.4.3/switch-random.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 58.8 | 3.8 | 0.9 | 1.9 | 215 | 4.0 |
| wan → verylow | rsh (TCP) | 2/2 | 52.0 | 5.2 | 2.9 | 5.2 | 354 | 2.0 |
| wan → verylow | OpenSSH | 2/2 | 55.1 | 0.6 | — | — | 7167 | 5.0 |
| wan → verylow | ET | 2/2 | 49.2 | 0.2 | — | — | 7579 | — |
| wan → verylow | mosh | 2/2 | 18.5 | 5.4 | 3.9 | 4.0 | 818 | 0.5 |
| lan → highlat | rsh (UDP) | 2/2 | 59.2 | 56.6 | 32.6 | 47.6 | 154 | 1.0 |
| lan → highlat | rsh (TCP) | 2/2 | 59.0 | 47.3 | 3.8 | 44.2 | 154 | 2.0 |
| lan → highlat | OpenSSH | 2/2 | 59.3 | 50.2 | 4.1 | 49.0 | 152 | 2.0 |
| lan → highlat | ET | 2/2 | 59.2 | 50.4 | 4.6 | 49.5 | 152 | 2.0 |
| lan → highlat | mosh | 2/2 | 45.7 | 10.1 | 6.5 | 6.5 | 162 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 58.7 | 23.8 | 19.6 | 21.0 | 98 | 1.0 |
| lan → lowbw | rsh (TCP) | 2/2 | 59.4 | 23.9 | 9.5 | 20.7 | 143 | 1.0 |
| lan → lowbw | OpenSSH | 2/2 | 59.2 | 7.2 | 3.7 | 4.5 | 3034 | 0.0 |
| lan → lowbw | ET | 2/2 | 59.1 | 4.3 | 1.8 | 1.9 | 2306 | 0.0 |
| lan → lowbw | mosh | 2/2 | 45.9 | 13.8 | 7.3 | 9.1 | 108 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 25.3 | 53.6 | 34.8 | 46.1 | 154 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 22.9 | 12.2 | 1.6 | 4.9 | 179 | 3.5 |
| lowbw → highlat | OpenSSH | 2/2 | 9.9 | 8.5 | 3.3 | 3.6 | 3814 | 2.0 |
| lowbw → highlat | ET | 2/2 | 10.1 | 4.6 | 1.6 | 3.3 | 2422 | 2.0 |
| lowbw → highlat | mosh | 2/2 | 16.4 | 7.3 | 6.4 | 6.5 | 162 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 57.9 | 55.4 | 31.3 | 46.3 | 54 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 29.9 | 16.8 | 3.2 | 5.4 | 62 | 0.0 |
| highlat → lossy | OpenSSH | 2/2 | 40.5 | 16.5 | 4.8 | 7.4 | 464 | 0.0 |
| highlat → lossy | ET | 2/2 | 7.9 | 10.9 | 3.2 | 4.9 | 3636 | 2.5 |
| highlat → lossy | mosh | 2/2 | 6.7 | 11.9 | 1.9 | 5.2 | 62 | 4.5 |

### Coding agent TUI

![Coding agent TUI FPS and lows after each link change](docs/bench/v0.4.3/switch-agent.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 58.5 | 57.4 | 29.4 | 49.0 | 57 | 1.0 |
| wan → verylow | rsh (TCP) | 2/2 | 58.5 | 58.2 | 40.5 | 50.0 | 58 | 1.0 |
| wan → verylow | OpenSSH | 2/2 | 58.7 | 4.3 | 1.6 | 1.8 | 3452 | 1.0 |
| wan → verylow | ET | 2/2 | 57.0 | 5.7 | 4.2 | 5.2 | 3834 | 1.0 |
| wan → verylow | mosh | 2/2 | 18.4 | 17.2 | 14.5 | 15.2 | 72 | 0.0 |
| lan → highlat | rsh (UDP) | 2/2 | 58.6 | 57.9 | 44.2 | 49.5 | 152 | 1.0 |
| lan → highlat | rsh (TCP) | 2/2 | 59.0 | 57.7 | 40.2 | 50.0 | 152 | 1.0 |
| lan → highlat | OpenSSH | 2/2 | 59.2 | 51.8 | 22.9 | 48.8 | 151 | 2.0 |
| lan → highlat | ET | 2/2 | 59.0 | 50.1 | 4.1 | 48.5 | 151 | 2.0 |
| lan → highlat | mosh | 2/2 | 45.5 | 10.0 | 6.5 | 6.6 | 160 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 58.8 | 59.2 | 42.9 | 49.8 | 54 | 0.5 |
| lan → lowbw | rsh (TCP) | 2/2 | 59.4 | 59.6 | 44.1 | 49.0 | 54 | 0.0 |
| lan → lowbw | OpenSSH | 2/2 | 59.1 | 5.8 | 1.9 | 1.9 | 1825 | 0.0 |
| lan → lowbw | ET | 2/2 | 59.3 | 5.7 | 1.8 | 1.9 | 1916 | 0.0 |
| lan → lowbw | mosh | 2/2 | 44.4 | 22.0 | 17.0 | 17.5 | 63 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 58.9 | 57.0 | 45.5 | 49.0 | 152 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 58.1 | 10.6 | 5.2 | 6.0 | 158 | 0.0 |
| lowbw → highlat | OpenSSH | 2/2 | 39.7 | 8.8 | 3.4 | 3.6 | 2221 | 1.0 |
| lowbw → highlat | ET | 2/2 | 39.5 | 10.0 | 3.6 | 4.1 | 2034 | 1.0 |
| lowbw → highlat | mosh | 2/2 | 18.4 | 7.7 | 6.4 | 6.4 | 160 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 58.4 | 57.6 | 44.4 | 49.5 | 52 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 53.8 | 32.9 | 6.6 | 9.4 | 56 | 0.0 |
| highlat → lossy | OpenSSH | 2/2 | 57.8 | 28.5 | 6.2 | 8.8 | 63 | 0.0 |
| highlat → lossy | ET | 2/2 | 41.9 | 30.1 | 6.6 | 11.2 | 116 | 0.0 |
| highlat → lossy | mosh | 2/2 | 6.7 | 14.4 | 6.7 | 8.7 | 60 | 2.5 |

## 10. Outage, roaming, reattachment and UDP block

Two runs each on RTT 100 ms. Outage is five seconds; roaming is watched for eight seconds. Reattachment restarts the client. UDP-block connection is watched for 15 seconds.

![Recovery and connection times for connectivity events](docs/bench/v0.4.3/events.svg)

| Event | Tool | Observed | Time s | Same shell | Errors |
| --- | --- | --- | --- | --- | --- |
| After 5 s outage | rsh (UDP) | 2/2 | 0.04 | — | 0 |
| After 5 s outage | rsh (TCP) | 2/2 | 2.23 | — | 0 |
| After 5 s outage | OpenSSH | 2/2 | 4.83 | — | 0 |
| After 5 s outage | ET | 2/2 | 4.86 | — | 0 |
| After 5 s outage | mosh | 2/2 | 1.04 | — | 0 |
| After IP change | rsh (UDP) | 2/2 | 2.03 | — | 0 |
| After IP change | rsh (TCP) | 2/2 | 7.01 | — | 0 |
| After IP change | OpenSSH | 0/2 | — | — | 0 |
| After IP change | ET | 0/2 | — | — | 0 |
| After IP change | mosh | 2/2 | 3.12 | — | 0 |
| Client restart | rsh (UDP) | 2/2 | 0.58 | 2/2 | 0 |
| Client restart | rsh (TCP) | 2/2 | 2.05 | 2/2 | 0 |
| Client restart | OpenSSH | 2/2 | 1.63 | 0/2 | 0 |
| Client restart | ET | 2/2 | 2.15 | 0/2 | 0 |
| Client restart | mosh | 2/2 | 2.00 | 0/2 | 0 |
| UDP silently blocked | rsh (UDP) | 2/2 | 1.83 | — | 0 |
| UDP silently blocked | rsh (TCP) | 2/2 | 1.83 | — | 0 |
| UDP silently blocked | OpenSSH | 2/2 | 1.39 | — | 0 |
| UDP silently blocked | ET | 2/2 | 1.90 | — | 0 |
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

![Moving UDP cohort FPS and lows](docs/bench/v0.4.3/moving.svg)

| Cohort | Evaluation | Scene | Tool | Avg FPS | 1% low | 5% low | Age ms | Maxgap ms | Scene RX MiB | Client RSS MiB | Server RSS MiB | End marker |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| UDP | 0 | Dashboard | OpenSSH | 19.40 | 3.31 | 10.20 | 289 | 9986 | 14.14 | 8.20 | 20.06 | seen |
| UDP | 0 | Dashboard | ET | 21.33 | 1.77 | 8.20 | 492 | 3838 | 17.00 | 22.39 | 46.31 | seen |
| UDP | 0 | Dashboard | mosh | 14.85 | 2.81 | 5.62 | 56 | 1077 | 0.61 | 14.43 | 20.34 | seen |
| UDP | 0 | Dashboard | rsh (UDP) | 39.20 | 5.99 | 20.00 | 52 | 1456 | 1.18 | 4.29 | 6.48 | seen |
| UDP | 0 | Random screen | OpenSSH | 13.88 | 1.06 | 4.69 | 1061 | 8287 | 16.49 | 6.66 | 14.58 | seen |
| UDP | 0 | Random screen | ET | 6.97 | 3.83 | 6.17 | 55 | 40455 | 123.35 | 49.88 | 122.94 | not seen |
| UDP | 0 | Random screen | mosh | 13.10 | 2.89 | 3.88 | 69 | 747 | 4.24 | 12.51 | 19.52 | seen |
| UDP | 0 | Random screen | rsh (UDP) | 28.42 | 3.06 | 9.80 | 58 | 1791 | 10.44 | 3.43 | 5.93 | seen |
| UDP | 0 | Coding agent TUI | OpenSSH | 22.92 | 2.98 | 12.20 | 134 | 10316 | 10.58 | 4.67 | 11.22 | seen |
| UDP | 0 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 131.65 | 46.02 | 476.12 | not seen |
| UDP | 0 | Coding agent TUI | mosh | 14.53 | 2.12 | 5.95 | 57 | 2116 | 0.34 | 9.47 | 17.13 | seen |
| UDP | 0 | Coding agent TUI | rsh (UDP) | 33.12 | 4.29 | 13.51 | 47 | 2160 | 0.48 | 3.15 | 5.70 | seen |
| UDP | 1 | Dashboard | OpenSSH | 20.30 | 1.78 | 8.40 | 409 | 3595 | 13.20 | 7.80 | 20.47 | seen |
| UDP | 1 | Dashboard | ET | 19.82 | 2.12 | 8.20 | 280 | 6050 | 17.59 | 23.13 | 535.37 | seen |
| UDP | 1 | Dashboard | mosh | 14.38 | 2.54 | 5.24 | 58 | 2084 | 0.60 | 14.56 | 27.38 | seen |
| UDP | 1 | Dashboard | rsh (UDP) | 32.33 | 3.51 | 12.66 | 49 | 2458 | 0.95 | 4.18 | 6.46 | seen |
| UDP | 1 | Random screen | OpenSSH | 9.50 | 0.88 | 3.88 | 54 | 10989 | 9.74 | 7.85 | 20.47 | seen |
| UDP | 1 | Random screen | ET | 20.68 | 2.93 | 10.00 | 2638 | 4819 | 22.55 | 36.50 | 557.09 | seen |
| UDP | 1 | Random screen | mosh | 12.83 | 2.88 | 3.72 | 69 | 1181 | 4.18 | 14.37 | 27.50 | seen |
| UDP | 1 | Random screen | rsh (UDP) | 28.13 | 3.02 | 9.43 | 58 | 1520 | 10.57 | 4.11 | 6.13 | seen |
| UDP | 1 | Coding agent TUI | OpenSSH | 25.68 | 8.33 | 13.16 | 182 | 7819 | 12.45 | 4.36 | 12.71 | seen |
| UDP | 1 | Coding agent TUI | ET | 31.10 | 4.27 | 16.67 | 219 | 4749 | 13.42 | 28.87 | 569.25 | seen |
| UDP | 1 | Coding agent TUI | mosh | 14.60 | 2.23 | 5.95 | 56 | 2115 | 0.34 | 9.48 | 25.86 | seen |
| UDP | 1 | Coding agent TUI | rsh (UDP) | 35.48 | 4.33 | 14.93 | 48 | 2087 | 0.50 | 4.06 | 5.71 | seen |

UDP cohort maximum replay application skew: 4.65ms.

![Moving TCP cohort FPS and lows](docs/bench/v0.4.3/moving-tcp.svg)

| Cohort | Evaluation | Scene | Tool | Avg FPS | 1% low | 5% low | Age ms | Maxgap ms | Scene RX MiB | Client RSS MiB | Server RSS MiB | End marker |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| TCP | 0 | Dashboard | OpenSSH | 10.57 | 0.76 | 3.64 | 55 | 7981 | 7.32 | 7.73 | 19.38 | seen |
| TCP | 0 | Dashboard | ET | 18.67 | 2.09 | 8.40 | 505 | 6724 | 19.96 | 17.64 | 590.72 | seen |
| TCP | 0 | Dashboard | mosh | 14.62 | 3.00 | 5.75 | 58 | 2110 | 0.61 | 14.21 | 36.69 | seen |
| TCP | 0 | Dashboard | rsh (TCP) | 27.50 | 3.36 | 8.47 | 48 | 1270 | 0.72 | 2.82 | 5.60 | seen |
| TCP | 0 | Random screen | OpenSSH | 8.15 | 0.62 | 2.65 | 51 | 14132 | 7.59 | 7.12 | 19.38 | seen |
| TCP | 0 | Random screen | ET | 8.88 | 2.83 | 8.26 | 64 | 31226 | 128.25 | 50.40 | 611.38 | not seen |
| TCP | 0 | Random screen | mosh | 12.97 | 2.88 | 3.82 | 69 | 744 | 4.21 | 12.00 | 35.81 | seen |
| TCP | 0 | Random screen | rsh (TCP) | 18.83 | 1.95 | 5.92 | 63 | 2055 | 6.68 | 2.88 | 5.44 | seen |
| TCP | 0 | Coding agent TUI | OpenSSH | 17.55 | 6.94 | 12.35 | 262 | 17103 | 8.07 | 4.41 | 11.45 | seen |
| TCP | 0 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 127.11 | 46.91 | 611.11 | not seen |
| TCP | 0 | Coding agent TUI | mosh | 14.62 | 2.49 | 5.99 | 57 | 2060 | 0.34 | 9.68 | 34.72 | seen |
| TCP | 0 | Coding agent TUI | rsh (TCP) | 26.37 | 2.99 | 9.43 | 48 | 1264 | 0.35 | 2.88 | 5.45 | seen |
| TCP | 1 | Dashboard | OpenSSH | 20.63 | 2.09 | 8.70 | 465 | 3526 | 13.22 | 7.99 | 19.58 | seen |
| TCP | 1 | Dashboard | ET | 20.48 | 2.09 | 7.52 | 303 | 2848 | 15.19 | 18.02 | 629.20 | seen |
| TCP | 1 | Dashboard | mosh | 14.82 | 3.39 | 5.56 | 57 | 1071 | 0.61 | 14.57 | 45.05 | seen |
| TCP | 1 | Dashboard | rsh (TCP) | 26.90 | 2.91 | 11.36 | 49 | 3185 | 0.70 | 2.48 | 5.64 | seen |
| TCP | 1 | Random screen | OpenSSH | 15.30 | 1.01 | 5.15 | 1066 | 7345 | 16.30 | 8.10 | 19.58 | seen |
| TCP | 1 | Random screen | ET | 6.85 | 1.05 | 4.74 | 57 | 29997 | 122.09 | 36.05 | 646.74 | not seen |
| TCP | 1 | Random screen | mosh | 13.08 | 2.90 | 3.91 | 70 | 752 | 4.25 | 14.50 | 45.20 | seen |
| TCP | 1 | Random screen | rsh (TCP) | 21.83 | 2.92 | 7.30 | 58 | 2313 | 7.55 | 3.04 | 5.82 | seen |
| TCP | 1 | Coding agent TUI | OpenSSH | 30.20 | 3.64 | 16.95 | 153 | 6229 | 12.78 | 4.40 | 11.89 | seen |
| TCP | 1 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 132.28 | 30.93 | 646.33 | not seen |
| TCP | 1 | Coding agent TUI | mosh | 14.62 | 2.21 | 6.25 | 56 | 2111 | 0.35 | 9.45 | 43.24 | seen |
| TCP | 1 | Coding agent TUI | rsh (TCP) | 28.15 | 3.27 | 9.90 | 48 | 1415 | 0.37 | 2.99 | 5.49 | seen |

TCP cohort maximum replay application skew: 28.26ms.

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

Static render jobs: 300/300 measured; switch jobs: 150/150 measured. All tests use the same full batch. Collection failures: 2; expected mosh UDP-block no-prompt cases: 2. No failed job was silently converted to a numeric result.

Results cover synthetic isolated paths on one shared host, not fairness with cross traffic, real radio traces, independent hardware replications or statistical confidence intervals. Static nominal loss percentages do not guarantee equal realized drops across protocols. High average FPS can coexist with worse tails; compare the average and percentile columns separately. No universal win or non-regression claim is made.

## Data and reproduction

| Source run | Jobs | Used for | Original SHA-256 |
| --- | --- | --- | --- |
| full-suite.json | 700 | echo, flood, outage, reattach, render, roam, sessions, switch, udpblock | e4db563ad3d73651faf91258108059b503a0b3813a58eb4f80514e3d9c720ea3 |

The [static snapshot](docs/bench/data/v0.4.3/static.json) contains the complete
batch, options, frame gaps, resource samples and errors. Separate moving
[UDP](docs/bench/data/v0.4.3/moving-udp.json) and
[TCP](docs/bench/data/v0.4.3/moving-tcp.json) snapshots retain both evaluations,
per-scene results, windows, scene counters and network replay traces.
The [environment manifest](docs/bench/data/v0.4.3/environment.json) records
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
