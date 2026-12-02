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
| LAN | rsh (UDP) | 2/2 | 59.9 | 59.9 | 51.0 | 53.5 | 1 | 167 | 3.17 | 5.87 |
| LAN | rsh (TCP) | 2/2 | 59.7 | 59.7 | 50.8 | 53.2 | 1 | 178 | 3.12 | 6.04 |
| LAN | OpenSSH | 2/2 | 59.8 | 59.8 | 46.3 | 52.6 | 1 | 2482 | 7.37 | 18.49 |
| LAN | ET | 2/2 | 59.8 | 59.8 | 48.5 | 52.9 | 1 | 2444 | 17.70 | 14.69 |
| LAN | mosh | 2/2 | 46.5 | 46.5 | 37.7 | 41.7 | 10 | 234 | 14.87 | 10.54 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.8 | 59.8 | 46.1 | 50.5 | 52 | 167 | 3.16 | 5.53 |
| RTT 100 ms | rsh (TCP) | 2/2 | 59.4 | 59.4 | 44.1 | 50.8 | 52 | 177 | 3.21 | 5.52 |
| RTT 100 ms | OpenSSH | 2/2 | 59.7 | 59.7 | 47.4 | 50.8 | 51 | 2510 | 7.38 | 18.46 |
| RTT 100 ms | ET | 2/2 | 59.0 | 59.0 | 46.7 | 50.8 | 52 | 2468 | 17.56 | 15.31 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.6 | 18.0 | 60 | 104 | 14.39 | 10.50 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 58.7 | 58.7 | 31.4 | 49.0 | 53 | 165 | 3.16 | 5.59 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.0 | 59.0 | 34.4 | 50.3 | 53 | 177 | 3.20 | 5.51 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 59.5 | 59.5 | 45.0 | 51.3 | 59 | 2510 | 7.38 | 18.51 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 59.0 | 59.0 | 43.3 | 49.3 | 60 | 2469 | 16.42 | 15.25 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.8 | 18.8 | 17.1 | 17.9 | 62 | 102 | 14.46 | 10.52 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.4 | 59.4 | 39.7 | 49.8 | 55 | 168 | 3.19 | 5.52 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.5 | 59.5 | 44.1 | 51.3 | 55 | 178 | 3.21 | 5.59 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 15.6 | 15.6 | 6.4 | 6.9 | 1698 | 977 | 7.43 | 19.34 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 18.4 | 18.4 | 6.4 | 7.4 | 1927 | 976 | 15.43 | 14.54 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 17.9 | 17.9 | 16.7 | 17.1 | 67 | 98 | 14.39 | 10.49 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.2 | 59.2 | 36.5 | 49.0 | 63 | 168 | 3.17 | 5.64 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.6 | 59.6 | 44.1 | 49.0 | 64 | 184 | 3.17 | 5.85 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 6.0 | 6.0 | 3.5 | 4.9 | 3831 | 250 | 7.37 | 19.43 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 6.1 | 6.1 | 4.0 | 4.2 | 3820 | 250 | 18.07 | 14.36 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 15.8 | 15.8 | 13.7 | 14.8 | 82 | 88 | 14.43 | 10.41 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 15.5 | 15.5 | 10.7 | 11.6 | 114 | 59 | 3.19 | 5.97 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 15.3 | 15.3 | 5.1 | 11.4 | 224 | 63 | 3.20 | 5.69 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 1.4 | 1.4 | 1.0 | 1.0 | 4264 | 62 | 7.38 | 19.45 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 1.6 | 1.6 | 1.1 | 1.1 | 4428 | 62 | 16.92 | 13.94 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 10.2 | 10.2 | 7.1 | 8.5 | 156 | 59 | 14.49 | 10.43 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 57.5 | 57.5 | 40.8 | 50.3 | 108 | 284 | 3.26 | 5.65 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 43.2 | 43.2 | 4.5 | 18.5 | 110 | 158 | 3.21 | 5.60 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 9.1 | 9.1 | 3.5 | 3.5 | 2582 | 500 | 7.43 | 19.49 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 7.4 | 7.4 | 1.4 | 3.3 | 2614 | 476 | 17.69 | 14.25 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 9.3 | 9.3 | 8.8 | 9.0 | 121 | 50 | 14.51 | 10.40 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 30.4 | 30.4 | 1.9 | 33.3 | 216 | 160 | 3.43 | 6.00 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 19.4 | 19.4 | 1.9 | 3.7 | 234 | 128 | 3.31 | 5.65 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 4.0 | 4.0 | 0.3 | 1.8 | 4851 | 250 | 7.38 | 19.36 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 3.4 | 3.4 | 1.1 | 1.2 | 2816 | 204 | 17.31 | 13.61 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.7 | 4.7 | 4.6 | 4.6 | 232 | 26 | 14.43 | 10.30 |
| RTT 300 ms | rsh (UDP) | 2/2 | 58.9 | 58.9 | 32.4 | 49.0 | 152 | 166 | 3.17 | 5.50 |
| RTT 300 ms | rsh (TCP) | 2/2 | 58.1 | 58.1 | 34.5 | 48.8 | 152 | 178 | 3.23 | 5.55 |
| RTT 300 ms | OpenSSH | 2/2 | 57.8 | 57.8 | 23.3 | 48.3 | 152 | 2504 | 7.44 | 18.51 |
| RTT 300 ms | ET | 2/2 | 54.1 | 54.1 | 25.5 | 50.3 | 152 | 2462 | 15.93 | 15.35 |
| RTT 300 ms | mosh | 2/2 | 6.6 | 6.6 | 6.3 | 6.4 | 159 | 37 | 14.69 | 10.28 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 59.3 | 59.3 | 46.3 | 49.3 | 52 | 308 | 3.18 | 5.96 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 32.8 | 32.8 | 5.9 | 9.5 | 56 | 149 | 3.26 | 5.85 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 17.9 | 17.9 | 4.2 | 5.0 | 550 | 1484 | 7.52 | 18.86 |
| 2% loss · RTT 100 ms | ET | 2/2 | 13.1 | 13.1 | 4.0 | 5.0 | 900 | 1212 | 18.15 | 14.31 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 16.7 | 16.7 | 3.7 | 17.6 | 60 | 102 | 14.37 | 10.69 |

## 2. Random full-screen rendering

Every cell changes each frame. This workload compresses less effectively
and exposes a different bandwidth and frame-gap tradeoff than the dashboard.


![Random-screen FPS, 1% low and 5% low by link and transport](docs/bench/v0.4.3/fps-random.svg)

| Link | Tool | Completed | Avg FPS | Median FPS | 1% low | 5% low | Age ms | RX kbit/s | Client RSS MiB | Server RSS MiB |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| LAN | rsh (UDP) | 2/2 | 59.1 | 59.1 | 35.6 | 48.8 | 3 | 2666 | 3.21 | 5.63 |
| LAN | rsh (TCP) | 2/2 | 59.1 | 59.1 | 35.6 | 49.3 | 3 | 2596 | 3.25 | 6.00 |
| LAN | OpenSSH | 2/2 | 59.7 | 59.7 | 49.8 | 52.4 | 2 | 5782 | 7.37 | 18.48 |
| LAN | ET | 2/2 | 59.7 | 59.7 | 50.0 | 53.5 | 2 | 5719 | 18.03 | 16.47 |
| LAN | mosh | 2/2 | 46.5 | 46.5 | 37.5 | 40.7 | 11 | 2018 | 15.43 | 10.53 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.0 | 59.0 | 31.2 | 47.2 | 54 | 2677 | 3.16 | 5.60 |
| RTT 100 ms | rsh (TCP) | 2/2 | 57.0 | 57.0 | 25.0 | 45.5 | 54 | 2592 | 3.28 | 5.68 |
| RTT 100 ms | OpenSSH | 2/2 | 58.5 | 58.5 | 26.7 | 48.3 | 52 | 5794 | 7.44 | 18.52 |
| RTT 100 ms | ET | 2/2 | 56.2 | 56.2 | 13.9 | 48.8 | 52 | 5736 | 17.34 | 16.82 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.3 | 17.8 | 62 | 815 | 14.42 | 10.46 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 57.2 | 57.2 | 28.4 | 44.6 | 64 | 2647 | 3.23 | 5.71 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 56.7 | 56.7 | 26.0 | 43.3 | 64 | 2596 | 3.26 | 5.74 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 49.8 | 49.8 | 32.5 | 41.5 | 790 | 4844 | 7.40 | 18.54 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 45.8 | 45.8 | 24.3 | 29.1 | 841 | 4806 | 18.11 | 16.55 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 17.7 | 17.7 | 15.2 | 16.7 | 70 | 766 | 14.45 | 10.42 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 24.4 | 24.4 | 17.6 | 21.3 | 101 | 942 | 3.16 | 5.70 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 24.0 | 24.0 | 11.6 | 20.0 | 125 | 937 | 3.21 | 5.60 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 8.1 | 8.1 | 6.3 | 6.7 | 3004 | 979 | 7.47 | 19.72 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 8.6 | 8.6 | 4.3 | 5.2 | 3095 | 976 | 17.18 | 15.07 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 16.2 | 16.2 | 14.3 | 15.4 | 106 | 702 | 14.62 | 10.45 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 6.5 | 6.5 | 5.7 | 5.9 | 214 | 248 | 3.16 | 5.95 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 6.3 | 6.3 | 5.7 | 5.9 | 342 | 252 | 3.21 | 5.99 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 2.3 | 2.3 | 1.3 | 1.4 | 3741 | 249 | 7.40 | 19.51 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 2.4 | 2.4 | 1.3 | 1.6 | 3734 | 249 | 18.08 | 14.48 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 5.6 | 5.6 | 4.0 | 4.0 | 492 | 239 | 14.92 | 11.04 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 1.2 | 1.2 | 0.9 | 0.9 | 616 | 64 | 3.11 | 5.75 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 1.5 | 1.5 | 0.9 | 1.0 | 1040 | 62 | 3.21 | 6.05 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 0.6 | 0.6 | — | — | 3988 | 62 | 7.37 | 19.48 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 0.7 | 0.7 | 0.4 | 0.4 | 5158 | 62 | 18.07 | 13.66 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 1.5 | 1.5 | 1.5 | 1.5 | 3982 | 64 | 14.88 | 13.00 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 8.4 | 8.4 | 2.2 | 3.0 | 190 | 407 | 3.49 | 5.66 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 9.6 | 9.6 | 2.8 | 3.5 | 197 | 390 | 3.29 | 5.65 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 3.3 | 3.3 | 0.5 | 0.6 | 3326 | 502 | 7.40 | 19.75 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 4.0 | 4.0 | 2.1 | 2.6 | 3364 | 477 | 18.05 | 14.23 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 7.8 | 7.8 | 7.2 | 7.6 | 198 | 344 | 14.66 | 10.32 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 3.6 | 3.6 | 1.0 | 1.3 | 378 | 201 | 3.46 | 5.79 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 4.7 | 4.7 | 1.0 | 2.5 | 698 | 217 | 3.18 | 6.11 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 1.8 | 1.8 | 0.4 | 1.2 | 4191 | 238 | 7.58 | 19.51 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 1.6 | 1.6 | 0.4 | 0.5 | 3616 | 248 | 17.14 | 13.71 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 3.8 | 3.8 | 1.1 | 2.2 | 386 | 184 | 14.43 | 10.49 |
| RTT 300 ms | rsh (UDP) | 2/2 | 58.5 | 58.5 | 31.4 | 44.2 | 154 | 2720 | 3.19 | 5.78 |
| RTT 300 ms | rsh (TCP) | 2/2 | 51.4 | 51.4 | 11.0 | 43.9 | 154 | 2416 | 3.32 | 5.80 |
| RTT 300 ms | OpenSSH | 2/2 | 53.6 | 53.6 | 12.3 | 34.2 | 152 | 5794 | 7.71 | 18.64 |
| RTT 300 ms | ET | 2/2 | 46.0 | 46.0 | 3.9 | 37.7 | 153 | 5742 | 16.26 | 16.97 |
| RTT 300 ms | mosh | 2/2 | 6.6 | 6.6 | 6.4 | 6.4 | 162 | 284 | 14.31 | 10.23 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 56.9 | 56.9 | 31.0 | 46.7 | 54 | 5128 | 3.77 | 6.00 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 15.4 | 15.4 | 3.3 | 5.0 | 71 | 1085 | 3.46 | 6.32 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 10.2 | 10.2 | 3.3 | 5.0 | 3218 | 1420 | 7.59 | 20.08 |
| 2% loss · RTT 100 ms | ET | 2/2 | 9.8 | 9.8 | 3.2 | 4.9 | 1932 | 1852 | 18.20 | 15.67 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 16.1 | 16.1 | 3.7 | 6.4 | 62 | 796 | 14.44 | 10.92 |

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
| LAN | rsh (UDP) | 2/2 | 59.9 | 59.9 | 50.3 | 52.9 | 1 | 83 | 3.13 | 5.56 |
| LAN | rsh (TCP) | 2/2 | 59.8 | 59.8 | 51.0 | 53.5 | 1 | 93 | 3.13 | 5.49 |
| LAN | OpenSSH | 2/2 | 59.7 | 59.7 | 47.8 | 52.4 | 1 | 1862 | 7.37 | 18.51 |
| LAN | ET | 2/2 | 60.0 | 60.0 | 51.3 | 53.5 | 1 | 1841 | 18.07 | 14.29 |
| LAN | mosh | 2/2 | 45.9 | 45.9 | 35.0 | 38.8 | 10 | 134 | 15.25 | 10.44 |
| RTT 100 ms | rsh (UDP) | 2/2 | 59.6 | 59.6 | 44.8 | 50.5 | 52 | 82 | 3.12 | 5.56 |
| RTT 100 ms | rsh (TCP) | 2/2 | 59.4 | 59.4 | 39.7 | 49.0 | 52 | 94 | 3.13 | 5.46 |
| RTT 100 ms | OpenSSH | 2/2 | 59.5 | 59.5 | 42.7 | 50.3 | 51 | 1888 | 7.38 | 18.50 |
| RTT 100 ms | ET | 2/2 | 59.4 | 59.4 | 46.5 | 50.8 | 51 | 1860 | 17.09 | 14.77 |
| RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.6 | 17.9 | 60 | 58 | 14.75 | 10.46 |
| 5 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.9 | 59.9 | 46.7 | 49.8 | 52 | 82 | 3.13 | 5.61 |
| 5 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.5 | 59.5 | 45.0 | 50.5 | 52 | 93 | 3.15 | 5.47 |
| 5 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 59.7 | 59.7 | 41.3 | 50.8 | 58 | 1887 | 7.37 | 18.45 |
| 5 Mbit/s · RTT 100 ms | ET | 2/2 | 59.1 | 59.1 | 35.1 | 50.3 | 58 | 1860 | 17.63 | 14.84 |
| 5 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.9 | 18.9 | 17.5 | 17.8 | 61 | 58 | 14.75 | 10.46 |
| 1 Mbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.5 | 59.5 | 45.7 | 49.5 | 53 | 84 | 3.11 | 5.48 |
| 1 Mbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.9 | 59.9 | 46.1 | 50.8 | 53 | 93 | 3.14 | 5.57 |
| 1 Mbit/s · RTT 100 ms | OpenSSH | 2/2 | 27.6 | 27.6 | 6.8 | 13.8 | 1086 | 979 | 7.38 | 18.80 |
| 1 Mbit/s · RTT 100 ms | ET | 2/2 | 30.8 | 30.8 | 9.2 | 19.6 | 1238 | 974 | 16.77 | 14.38 |
| 1 Mbit/s · RTT 100 ms | mosh | 2/2 | 18.3 | 18.3 | 16.2 | 17.5 | 64 | 55 | 14.74 | 10.38 |
| 256 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 59.2 | 59.2 | 40.0 | 50.0 | 57 | 84 | 3.12 | 5.91 |
| 256 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 59.3 | 59.3 | 42.9 | 50.5 | 58 | 93 | 3.14 | 6.03 |
| 256 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 9.9 | 9.9 | 5.2 | 5.3 | 3089 | 250 | 7.35 | 19.23 |
| 256 kbit/s · RTT 100 ms | ET | 2/2 | 9.9 | 9.9 | 5.3 | 7.0 | 3093 | 250 | 18.06 | 14.40 |
| 256 kbit/s · RTT 100 ms | mosh | 2/2 | 17.1 | 17.1 | 13.7 | 15.1 | 73 | 50 | 14.75 | 10.44 |
| 64 kbit/s · RTT 100 ms | rsh (UDP) | 2/2 | 43.9 | 43.9 | 21.6 | 39.7 | 114 | 63 | 3.11 | 5.71 |
| 64 kbit/s · RTT 100 ms | rsh (TCP) | 2/2 | 36.2 | 36.2 | 13.4 | 28.1 | 153 | 63 | 3.15 | 5.92 |
| 64 kbit/s · RTT 100 ms | OpenSSH | 2/2 | 2.6 | 2.6 | 1.6 | 1.7 | 3974 | 62 | 7.37 | 19.35 |
| 64 kbit/s · RTT 100 ms | ET | 2/2 | 2.6 | 2.6 | 1.8 | 1.8 | 4260 | 60 | 15.73 | 13.58 |
| 64 kbit/s · RTT 100 ms | mosh | 2/2 | 13.1 | 13.1 | 7.8 | 9.9 | 100 | 40 | 14.71 | 10.41 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (UDP) | 2/2 | 59.4 | 59.4 | 40.2 | 50.5 | 104 | 158 | 3.12 | 5.52 |
| 512 kbit/s · RTT 200 ms · 1% loss | rsh (TCP) | 2/2 | 43.4 | 43.4 | 3.7 | 27.9 | 108 | 92 | 3.16 | 5.96 |
| 512 kbit/s · RTT 200 ms · 1% loss | OpenSSH | 2/2 | 15.5 | 15.5 | 4.5 | 10.5 | 2570 | 494 | 7.64 | 18.92 |
| 512 kbit/s · RTT 200 ms · 1% loss | ET | 2/2 | 16.1 | 16.1 | 1.8 | 10.4 | 2262 | 499 | 17.66 | 14.33 |
| 512 kbit/s · RTT 200 ms · 1% loss | mosh | 2/2 | 9.2 | 9.2 | 8.6 | 9.0 | 116 | 30 | 14.75 | 10.51 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (UDP) | 2/2 | 54.9 | 54.9 | 30.5 | 46.5 | 208 | 154 | 3.15 | 5.96 |
| 256 kbit/s · RTT 400 ms · 2% loss | rsh (TCP) | 2/2 | 27.5 | 27.5 | 2.1 | 7.4 | 216 | 76 | 3.17 | 5.64 |
| 256 kbit/s · RTT 400 ms · 2% loss | OpenSSH | 2/2 | 5.6 | 5.6 | 1.0 | 1.8 | 2762 | 249 | 7.54 | 19.48 |
| 256 kbit/s · RTT 400 ms · 2% loss | ET | 2/2 | 5.3 | 5.3 | 1.2 | 1.7 | 2332 | 214 | 16.20 | 13.53 |
| 256 kbit/s · RTT 400 ms · 2% loss | mosh | 2/2 | 4.5 | 4.5 | 1.2 | 4.5 | 225 | 19 | 14.66 | 10.41 |
| RTT 300 ms | rsh (UDP) | 2/2 | 59.8 | 59.8 | 46.3 | 50.0 | 152 | 82 | 3.13 | 5.58 |
| RTT 300 ms | rsh (TCP) | 2/2 | 58.5 | 58.5 | 41.2 | 49.8 | 152 | 94 | 3.12 | 5.95 |
| RTT 300 ms | OpenSSH | 2/2 | 58.8 | 58.8 | 37.3 | 49.5 | 152 | 1884 | 7.48 | 18.45 |
| RTT 300 ms | ET | 2/2 | 55.2 | 55.2 | 20.4 | 49.8 | 152 | 1859 | 16.30 | 14.19 |
| RTT 300 ms | mosh | 2/2 | 6.6 | 6.6 | 6.3 | 6.4 | 160 | 21 | 14.78 | 10.26 |
| 2% loss · RTT 100 ms | rsh (UDP) | 2/2 | 58.9 | 58.9 | 43.9 | 50.0 | 52 | 162 | 3.14 | 6.21 |
| 2% loss · RTT 100 ms | rsh (TCP) | 2/2 | 39.4 | 39.4 | 6.5 | 16.4 | 54 | 88 | 3.15 | 6.25 |
| 2% loss · RTT 100 ms | OpenSSH | 2/2 | 15.4 | 15.4 | 2.7 | 4.8 | 193 | 1069 | 7.68 | 18.90 |
| 2% loss · RTT 100 ms | ET | 2/2 | 19.7 | 19.7 | 4.8 | 9.2 | 569 | 1228 | 16.86 | 14.79 |
| 2% loss · RTT 100 ms | mosh | 2/2 | 17.9 | 17.9 | 6.3 | 17.4 | 60 | 56 | 14.76 | 10.66 |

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
| LAN | **83** | 1862 | 1841 | 134 | **22.43×** | **22.18×** | **0.17** | 22.48× / 22.14× / 2.10× |
| RTT 100 ms | **82** | 1888 | 1860 | 58 | **22.88×** | **22.55×** | **0.17** | 22.92× / 22.64× / 2.22× |
| 5 Mbit/s · RTT 100 ms | **82** | 1887 | 1860 | 58 | **22.87×** | **22.55×** | **0.17** | 22.97× / 22.85× / 2.21× |
| 1 Mbit/s · RTT 100 ms | **84** | 979 | 974 | 55 | **11.72×** | **11.66×** | **0.17** | 25.30× / 22.58× / 2.14× |
| 256 kbit/s · RTT 100 ms | **84** | 250 | 250 | 50 | **2.97×** | **2.98×** | **0.17** | 17.78× / 17.85× / 2.04× |
| 64 kbit/s · RTT 100 ms | **63** | 62 | 60 | 40 | **0.98×** | **0.96×** | **0.18** | 16.48× / 16.21× / 2.10× |
| 512 kbit/s · RTT 200 ms · 1% loss | **158** | 494 | 499 | 30 | **3.12×** | **3.15×** | **0.33** | 12.48× / 11.82× / 1.20× |
| 256 kbit/s · RTT 400 ms · 2% loss | **154** | 249 | 214 | 19 | **1.62×** | **1.39×** | **0.34** | 16.10× / 14.48× / 1.49× |
| RTT 300 ms | **82** | 1884 | 1859 | 21 | **22.83×** | **22.53×** | **0.17** | 23.22× / 24.40× / 2.30× |
| 2% loss · RTT 100 ms | **162** | 1069 | 1228 | 56 | **6.62×** | **7.60×** | **0.33** | 26.02× / 25.12× / 1.14× |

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
| lan | rsh (UDP) | 0.34 | 1.00 | 1.00 | 1.31 | 1.52 |
| lan | rsh (TCP) | 0.36 | 1.01 | 1.00 | 1.23 | 1.42 |
| lan | OpenSSH | 5.07 | 2.18 | 1.28 | 0.24 | 0.32 |
| lan | ET | 4.99 | 1.52 | 1.04 | 0.47 | 0.63 |
| lan | mosh | 0.62 | 1.00 | 0.20 | 0.98 | 2.26 |
| wan | rsh (UDP) | 0.34 | 1.00 | 1.00 | 1.73 | 2.01 |
| wan | rsh (TCP) | 0.36 | 1.01 | 1.00 | 1.50 | 1.50 |
| wan | OpenSSH | 5.13 | 3.16 | 1.83 | 0.27 | 0.30 |
| wan | ET | 5.11 | 2.48 | 1.98 | 0.36 | 0.52 |
| wan | mosh | 0.67 | 0.99 | 0.48 | 0.58 | 2.06 |
| mid5 | rsh (UDP) | 0.34 | 1.01 | 1.01 | 1.83 | 2.39 |
| mid5 | rsh (TCP) | 0.37 | 1.02 | 1.01 | 1.60 | 1.92 |
| mid5 | OpenSSH | 5.15 | 3.18 | 2.11 | 0.45 | 0.34 |
| mid5 | ET | 5.11 | 2.52 | 2.12 | 0.47 | 0.54 |
| mid5 | mosh | 0.67 | 0.99 | 0.49 | 0.57 | 2.02 |
| lowbw | rsh (UDP) | 0.35 | 1.02 | 1.01 | 2.51 | 2.69 |
| lowbw | rsh (TCP) | 0.36 | 1.01 | 1.00 | 1.86 | 2.10 |
| lowbw | OpenSSH | 7.65 | 2.88 | 3.17 | 0.27 | 0.66 |
| lowbw | ET | 6.48 | 2.38 | 2.13 | 0.42 | 0.72 |
| lowbw | mosh | 0.67 | 1.01 | 0.50 | 0.67 | 2.41 |
| verylow | rsh (UDP) | 0.35 | 1.03 | 1.01 | 2.52 | 2.61 |
| verylow | rsh (TCP) | 0.38 | 1.23 | 1.01 | 2.27 | 2.34 |
| verylow | OpenSSH | 5.03 | 2.24 | 2.27 | 0.12 | 0.64 |
| verylow | ET | 5.00 | 2.09 | 1.88 | 0.43 | 0.86 |
| verylow | mosh | 0.68 | 1.06 | 0.53 | 0.80 | 3.15 |
| slow64k | rsh (UDP) | 0.46 | 1.06 | 1.03 | 0.81 | 1.37 |
| slow64k | rsh (TCP) | 0.50 | 1.43 | 1.02 | 0.82 | 1.48 |
| slow64k | OpenSSH | 5.18 | 3.64 | 3.75 | 0.08 | 0.52 |
| slow64k | ET | 4.84 | 2.19 | 2.22 | 0.34 | 0.70 |
| slow64k | mosh | 0.71 | 1.09 | 0.62 | 0.59 | 3.28 |
| mobile | rsh (UDP) | 0.60 | 1.77 | 1.01 | 2.48 | 2.78 |
| mobile | rsh (TCP) | 0.45 | 1.31 | 1.08 | 1.54 | 2.12 |
| mobile | OpenSSH | 7.54 | 3.36 | 3.35 | 0.21 | 0.69 |
| mobile | ET | 8.17 | 3.30 | 2.99 | 0.36 | 0.65 |
| mobile | mosh | 0.66 | 0.99 | 0.96 | 0.42 | 2.43 |
| badmobile | rsh (UDP) | 0.65 | 1.82 | 1.28 | 1.92 | 3.30 |
| badmobile | rsh (TCP) | 0.80 | 1.78 | 1.48 | 0.89 | 1.87 |
| badmobile | OpenSSH | 7.53 | 3.27 | 3.45 | 0.10 | 0.46 |
| badmobile | ET | 7.40 | 3.06 | 2.58 | 0.40 | 0.77 |
| badmobile | mosh | 0.68 | 0.99 | 0.99 | 0.30 | 3.05 |
| highlat | rsh (UDP) | 0.34 | 1.01 | 0.99 | 2.26 | 2.66 |
| highlat | rsh (TCP) | 0.37 | 1.02 | 1.00 | 1.86 | 2.01 |
| highlat | OpenSSH | 5.29 | 3.15 | 2.07 | 0.38 | 0.46 |
| highlat | ET | 5.55 | 2.53 | 2.12 | 0.59 | 0.90 |
| highlat | mosh | 0.68 | 0.98 | 0.97 | 0.27 | 2.01 |
| lossy | rsh (UDP) | 0.63 | 1.87 | 0.99 | 1.78 | 2.09 |
| lossy | rsh (TCP) | 0.56 | 1.40 | 1.27 | 1.01 | 1.48 |
| lossy | OpenSSH | 10.50 | 4.62 | 2.69 | 0.16 | 0.68 |
| lossy | ET | 11.54 | 4.85 | 3.17 | 0.35 | 0.63 |
| lossy | mosh | 0.74 | 1.14 | 0.53 | 0.62 | 2.38 |

### Random screen

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 5.51 | 4.96 | 1.06 | 2.33 | 2.48 |
| lan | rsh (TCP) | 5.36 | 1.05 | 2.08 | 2.42 | 2.46 |
| lan | OpenSSH | 11.83 | 3.17 | 1.81 | 0.27 | 0.33 |
| lan | ET | 11.70 | 1.87 | 1.81 | 0.54 | 0.64 |
| lan | mosh | 5.30 | 4.98 | 0.20 | 2.84 | 4.57 |
| wan | rsh (UDP) | 5.54 | 4.99 | 1.04 | 2.42 | 2.42 |
| wan | rsh (TCP) | 5.55 | 2.15 | 2.15 | 2.45 | 2.29 |
| wan | OpenSSH | 12.09 | 3.37 | 2.09 | 0.26 | 0.26 |
| wan | ET | 12.45 | 3.18 | 2.09 | 0.46 | 0.55 |
| wan | mosh | 5.28 | 4.97 | 0.49 | 1.50 | 3.72 |
| mid5 | rsh (UDP) | 5.64 | 5.10 | 2.12 | 2.55 | 2.44 |
| mid5 | rsh (TCP) | 5.59 | 2.63 | 3.63 | 2.59 | 2.27 |
| mid5 | OpenSSH | 11.89 | 4.59 | 4.07 | 0.48 | 0.65 |
| mid5 | ET | 12.81 | 4.82 | 4.02 | 0.49 | 0.51 |
| mid5 | mosh | 5.28 | 4.98 | 0.49 | 1.18 | 3.41 |
| lowbw | rsh (UDP) | 4.70 | 4.05 | 3.98 | 1.85 | 2.89 |
| lowbw | rsh (TCP) | 4.76 | 3.10 | 4.14 | 1.90 | 3.13 |
| lowbw | OpenSSH | 14.66 | 5.58 | 5.99 | 0.18 | 0.34 |
| lowbw | ET | 13.86 | 5.13 | 4.47 | 0.27 | 0.55 |
| lowbw | mosh | 5.29 | 4.99 | 0.50 | 1.50 | 4.06 |
| verylow | rsh (UDP) | 4.69 | 4.54 | 4.54 | 0.59 | 1.48 |
| verylow | rsh (TCP) | 4.87 | 4.45 | 4.93 | 0.66 | 1.71 |
| verylow | OpenSSH | 13.24 | 5.50 | 5.79 | 0.09 | 0.31 |
| verylow | ET | 12.99 | 5.32 | 5.07 | 0.33 | 0.71 |
| verylow | mosh | 5.21 | 4.92 | 0.98 | 0.64 | 4.00 |
| slow64k | rsh (UDP) | 6.51 | 16.92 | 16.50 | 0.32 | 1.25 |
| slow64k | rsh (TCP) | 5.00 | 5.53 | 4.90 | 0.20 | 1.29 |
| slow64k | OpenSSH | 12.51 | 6.67 | 7.50 | 0.08 | 0.27 |
| slow64k | ET | 10.81 | 4.86 | 4.93 | 0.29 | 0.60 |
| slow64k | mosh | 5.21 | 4.93 | 1.00 | 0.18 | 4.00 |
| mobile | rsh (UDP) | 5.88 | 5.08 | 4.38 | 0.84 | 1.79 |
| mobile | rsh (TCP) | 4.99 | 3.58 | 4.11 | 0.73 | 1.84 |
| mobile | OpenSSH | 18.59 | 8.27 | 8.77 | 0.10 | 0.27 |
| mobile | ET | 14.55 | 5.64 | 4.62 | 0.33 | 0.55 |
| mobile | mosh | 5.34 | 5.14 | 1.04 | 0.90 | 4.42 |
| badmobile | rsh (UDP) | 6.78 | 5.81 | 4.52 | 0.45 | 1.81 |
| badmobile | rsh (TCP) | 5.66 | 4.24 | 4.38 | 0.44 | 1.41 |
| badmobile | OpenSSH | 16.68 | 9.05 | 8.60 | 0.07 | 0.33 |
| badmobile | ET | 18.40 | 8.28 | 7.94 | 0.45 | 0.54 |
| badmobile | mosh | 5.92 | 5.60 | 1.00 | 0.56 | 4.42 |
| highlat | rsh (UDP) | 5.68 | 5.14 | 1.06 | 2.56 | 2.41 |
| highlat | rsh (TCP) | 5.75 | 2.21 | 2.20 | 2.65 | 2.27 |
| highlat | OpenSSH | 13.19 | 3.77 | 2.24 | 0.38 | 0.51 |
| highlat | ET | 15.22 | 3.41 | 2.93 | 0.53 | 0.80 |
| highlat | mosh | 5.24 | 5.06 | 1.12 | 0.59 | 3.58 |
| lossy | rsh (UDP) | 11.01 | 9.94 | 1.08 | 2.30 | 2.38 |
| lossy | rsh (TCP) | 8.56 | 4.27 | 3.84 | 1.06 | 2.27 |
| lossy | OpenSSH | 16.85 | 6.96 | 4.57 | 0.14 | 0.57 |
| lossy | ET | 22.92 | 8.67 | 3.96 | 0.26 | 0.49 |
| lossy | mosh | 6.06 | 5.72 | 0.52 | 1.06 | 3.38 |

### Coding agent TUI

| Link | Tool | RX KiB/frame | Packets in/frame | Packets out/frame | Client CPU % | Server CPU % |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 0.17 | 1.00 | 1.00 | 1.38 | 1.74 |
| lan | rsh (TCP) | 0.19 | 1.00 | 1.00 | 1.02 | 1.24 |
| lan | OpenSSH | 3.81 | 1.59 | 1.26 | 0.26 | 0.32 |
| lan | ET | 3.75 | 1.21 | 1.02 | 0.51 | 0.72 |
| lan | mosh | 0.36 | 1.00 | 0.20 | 0.73 | 2.12 |
| wan | rsh (UDP) | 0.17 | 1.01 | 1.00 | 1.46 | 1.79 |
| wan | rsh (TCP) | 0.19 | 1.02 | 1.01 | 1.34 | 1.75 |
| wan | OpenSSH | 3.87 | 2.41 | 1.47 | 0.24 | 0.27 |
| wan | ET | 3.82 | 2.03 | 1.71 | 0.32 | 0.41 |
| wan | mosh | 0.37 | 0.99 | 0.50 | 0.43 | 1.96 |
| mid5 | rsh (UDP) | 0.17 | 1.00 | 1.00 | 1.19 | 1.51 |
| mid5 | rsh (TCP) | 0.19 | 1.01 | 1.00 | 1.27 | 1.54 |
| mid5 | OpenSSH | 3.86 | 2.40 | 1.58 | 0.30 | 0.26 |
| mid5 | ET | 3.84 | 2.04 | 1.75 | 0.45 | 0.47 |
| mid5 | mosh | 0.37 | 1.01 | 0.49 | 0.30 | 1.51 |
| lowbw | rsh (UDP) | 0.17 | 1.02 | 1.01 | 1.09 | 1.40 |
| lowbw | rsh (TCP) | 0.19 | 1.00 | 1.00 | 0.97 | 1.24 |
| lowbw | OpenSSH | 4.33 | 1.90 | 1.80 | 0.29 | 0.27 |
| lowbw | ET | 3.86 | 1.53 | 1.26 | 0.35 | 0.61 |
| lowbw | mosh | 0.37 | 0.99 | 0.49 | 0.33 | 1.74 |
| verylow | rsh (UDP) | 0.17 | 1.04 | 1.02 | 1.29 | 1.80 |
| verylow | rsh (TCP) | 0.19 | 1.03 | 1.01 | 1.26 | 1.57 |
| verylow | OpenSSH | 3.08 | 1.35 | 1.49 | 0.09 | 0.48 |
| verylow | ET | 3.09 | 1.17 | 1.11 | 0.34 | 0.77 |
| verylow | mosh | 0.35 | 1.00 | 0.50 | 0.43 | 2.34 |
| slow64k | rsh (UDP) | 0.18 | 1.01 | 1.00 | 1.17 | 1.80 |
| slow64k | rsh (TCP) | 0.21 | 1.15 | 1.01 | 0.77 | 1.20 |
| slow64k | OpenSSH | 2.89 | 2.33 | 2.35 | 0.07 | 0.51 |
| slow64k | ET | 2.84 | 1.13 | 1.17 | 0.33 | 0.70 |
| slow64k | mosh | 0.37 | 1.00 | 0.51 | 0.38 | 2.53 |
| mobile | rsh (UDP) | 0.33 | 1.94 | 0.99 | 1.27 | 1.84 |
| mobile | rsh (TCP) | 0.26 | 1.43 | 1.24 | 0.84 | 1.32 |
| mobile | OpenSSH | 4.06 | 2.17 | 2.21 | 0.23 | 0.49 |
| mobile | ET | 3.85 | 1.64 | 1.56 | 0.35 | 0.62 |
| mobile | mosh | 0.39 | 1.12 | 0.93 | 0.26 | 2.01 |
| badmobile | rsh (UDP) | 0.34 | 2.02 | 1.01 | 1.67 | 2.02 |
| badmobile | rsh (TCP) | 0.35 | 1.73 | 1.44 | 0.79 | 1.73 |
| badmobile | OpenSSH | 5.50 | 2.84 | 2.51 | 0.12 | 0.78 |
| badmobile | ET | 4.94 | 2.22 | 1.87 | 0.35 | 0.71 |
| badmobile | mosh | 0.51 | 1.43 | 1.15 | 0.17 | 2.30 |
| highlat | rsh (UDP) | 0.17 | 1.00 | 0.99 | 1.08 | 1.39 |
| highlat | rsh (TCP) | 0.20 | 1.03 | 1.01 | 1.00 | 1.22 |
| highlat | OpenSSH | 3.91 | 2.38 | 1.45 | 0.23 | 0.57 |
| highlat | ET | 4.11 | 2.15 | 1.60 | 0.41 | 0.55 |
| highlat | mosh | 0.39 | 1.14 | 1.11 | 0.16 | 1.60 |
| lossy | rsh (UDP) | 0.33 | 1.98 | 0.99 | 1.21 | 1.67 |
| lossy | rsh (TCP) | 0.27 | 1.32 | 1.29 | 1.06 | 1.84 |
| lossy | OpenSSH | 8.71 | 4.04 | 2.48 | 0.09 | 0.44 |
| lossy | ET | 8.41 | 3.42 | 1.97 | 0.34 | 0.52 |
| lossy | mosh | 0.38 | 1.02 | 0.49 | 0.38 | 1.81 |

## 6. Resident memory

![Median client and server RSS while rendering](docs/bench/v0.4.3/memory.svg)

Per-link RSS for each scene is in sections 1–3. The chart pools the render samples across links and scenes.

### Ten simultaneous sessions

![Combined client and server RSS for ten idle sessions](docs/bench/v0.4.3/memory-sessions.svg)

| Tool | Runs | All clients MiB | Server MiB | Idle packets in/s | Idle packets out/s |
| --- | --- | --- | --- | --- | --- |
| rsh (UDP) | 2 | 25.05 | 10.12 | 2.00 | 2.00 |
| rsh (TCP) | 2 | 30.97 | 10.70 | 2.00 | 4.00 |
| OpenSSH | 2 | 73.71 | 148.65 | 0.00 | 0.00 |
| ET | 2 | 171.36 | 35.98 | 6.85 | 7.40 |
| mosh | 2 | 144.47 | 98.00 | 3.00 | 3.50 |

Each shell prints 3,000 lines, then becomes quiet. Packet rates are totals for the container's ten sessions. Both rsh transports have ten-session observations.

## 7. Connection and key echo

![Connection time in echo jobs](docs/bench/v0.4.3/connect.svg)

![Key echo latency](docs/bench/v0.4.3/echo.svg)

| Link | Tool | Echo runs | Connect s | Echo ms | Echo max ms | Packets in/key | Packets out/key |
| --- | --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 2/2 | 0.010 | 5.9 | 16.4 | 1.1 | 2.2 |
| lan | rsh (TCP) | 2/2 | 1.211 | 4.9 | 12.2 | 3.6 | 2.4 |
| lan | OpenSSH | 2/2 | 0.145 | 12.4 | 22.6 | 16.0 | 16.0 |
| lan | ET | 2/2 | 0.152 | 6.3 | 9.5 | 2.1 | 3.0 |
| lan | mosh | 2/2 | 0.241 | 17.1 | 23.2 | 2.5 | 2.2 |
| wan | rsh (UDP) | 2/2 | 0.325 | 6.0 | 106.6 | 1.5 | 2.5 |
| wan | rsh (TCP) | 2/2 | 1.827 | 6.0 | 107.0 | 3.4 | 2.4 |
| wan | OpenSSH | 2/2 | 1.380 | 115.6 | 127.7 | 21.1 | 22.5 |
| wan | ET | 2/2 | 1.916 | 107.2 | 110.2 | 1.2 | 2.4 |
| wan | mosh | 2/2 | 1.651 | 7.3 | 119.8 | 2.3 | 2.8 |
| mid5 | rsh (UDP) | 2/2 | 0.320 | 4.9 | 105.7 | 1.1 | 2.4 |
| mid5 | rsh (TCP) | 2/2 | 1.829 | 4.9 | 106.6 | 3.3 | 2.4 |
| mid5 | OpenSSH | 2/2 | 1.395 | 119.3 | 129.1 | 20.8 | 21.6 |
| mid5 | ET | 2/2 | 1.913 | 106.6 | 112.1 | 1.5 | 2.5 |
| mid5 | mosh | 2/2 | 1.732 | 5.5 | 120.1 | 2.3 | 2.8 |
| lowbw | rsh (UDP) | 2/2 | 0.327 | 5.5 | 110.2 | 1.3 | 2.4 |
| lowbw | rsh (TCP) | 2/2 | 1.832 | 6.0 | 105.6 | 3.3 | 2.3 |
| lowbw | OpenSSH | 2/2 | 1.438 | 116.9 | 129.8 | 20.5 | 21.2 |
| lowbw | ET | 2/2 | 1.944 | 108.1 | 111.7 | 1.6 | 2.5 |
| lowbw | mosh | 2/2 | 1.708 | 6.9 | 125.0 | 2.3 | 2.8 |
| verylow | rsh (UDP) | 2/2 | 0.368 | 5.8 | 114.8 | 2.2 | 2.5 |
| verylow | rsh (TCP) | 2/2 | 1.885 | 5.6 | 116.6 | 4.4 | 2.9 |
| verylow | OpenSSH | 2/2 | 1.574 | 118.7 | 127.4 | 20.6 | 22.1 |
| verylow | ET | 2/2 | 2.088 | 110.1 | 114.0 | 1.8 | 2.7 |
| verylow | mosh | 2/2 | 1.785 | 7.7 | 127.7 | 2.3 | 2.5 |
| slow64k | rsh (UDP) | 2/2 | 0.522 | 6.5 | 125.4 | 1.8 | 2.6 |
| slow64k | rsh (TCP) | 2/2 | 2.025 | 5.2 | 136.9 | 3.5 | 2.7 |
| slow64k | OpenSSH | 2/2 | 2.125 | 129.1 | 137.2 | 21.5 | 22.2 |
| slow64k | ET | 2/2 | 2.693 | 118.5 | 120.5 | 1.2 | 2.5 |
| slow64k | mosh | 2/2 | 2.381 | 7.3 | 149.9 | 2.3 | 2.1 |
| mobile | rsh (UDP) | 2/2 | 0.639 | 6.0 | 209.2 | 2.7 | 2.4 |
| mobile | rsh (TCP) | 2/2 | 2.446 | 6.3 | 209.4 | 4.5 | 2.7 |
| mobile | OpenSSH | 2/2 | 3.181 | 286.7 | 441.8 | 28.2 | 31.2 |
| mobile | ET | 2/2 | 3.931 | 209.4 | 214.5 | 1.1 | 2.3 |
| mobile | mosh | 2/2 | 3.047 | 7.4 | 490.6 | 3.3 | 2.7 |
| badmobile | rsh (UDP) | 2/2 | 1.357 | 6.7 | 413.4 | 1.4 | 2.3 |
| badmobile | rsh (TCP) | 2/2 | 3.574 | 5.8 | 410.1 | 3.6 | 3.0 |
| badmobile | OpenSSH | 2/2 | 6.154 | 515.7 | 852.6 | 23.4 | 26.9 |
| badmobile | ET | 2/2 | 8.537 | 409.4 | 413.2 | 1.0 | 2.2 |
| badmobile | mosh | 2/2 | 6.374 | 6.7 | 591.4 | 1.4 | 1.9 |
| highlat | rsh (UDP) | 2/2 | 0.925 | 6.8 | 304.1 | 1.2 | 2.5 |
| highlat | rsh (TCP) | 2/2 | 3.030 | 6.0 | 303.0 | 3.1 | 2.9 |
| highlat | OpenSSH | 2/2 | 3.792 | 318.6 | 332.4 | 31.6 | 33.8 |
| highlat | ET | 2/2 | 5.308 | 306.5 | 312.4 | 1.5 | 2.5 |
| highlat | mosh | 2/2 | 4.030 | 7.6 | 392.6 | 1.9 | 2.2 |
| lossy | rsh (UDP) | 2/2 | 0.320 | 4.0 | 108.4 | 2.0 | 2.4 |
| lossy | rsh (TCP) | 2/2 | 1.831 | 5.1 | 105.9 | 3.5 | 2.5 |
| lossy | OpenSSH | 2/2 | 1.373 | 119.0 | 255.9 | 20.4 | 22.4 |
| lossy | ET | 2/2 | 2.449 | 107.2 | 113.8 | 1.2 | 2.3 |
| lossy | mosh | 2/2 | 1.665 | 7.8 | 119.6 | 2.3 | 2.8 |

Ten keys per run. Echo includes predictive local output for mosh/rsh. Connection times come from these same echo jobs, including their startup path; they are not a new dedicated cold-install test.

## 8. Bulk output

![Time until the prompt returns after seq 1 100000](docs/bench/v0.4.3/flood.svg)

| Link | Tool | Completed | Completion s | 30 s timeouts | Errors | Terminal bytes |
| --- | --- | --- | --- | --- | --- | --- |
| lan | rsh (UDP) | 2/2 | 0.09 | 0 | 0 | 2457 |
| lan | rsh (TCP) | 2/2 | 0.06 | 0 | 0 | 2258 |
| lan | OpenSSH | 2/2 | 0.04 | 0 | 0 | 688960 |
| lan | ET | 2/2 | 0.07 | 0 | 0 | 688960 |
| lan | mosh | 2/2 | 0.12 | 0 | 0 | 1474 |
| wan | rsh (UDP) | 2/2 | 0.20 | 0 | 0 | 2647 |
| wan | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 2122 |
| wan | OpenSSH | 2/2 | 0.58 | 0 | 0 | 688960 |
| wan | ET | 2/2 | 1.10 | 0 | 0 | 688960 |
| wan | mosh | 2/2 | 0.33 | 0 | 0 | 1032 |
| mid5 | rsh (UDP) | 2/2 | 0.21 | 0 | 0 | 2868 |
| mid5 | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1987 |
| mid5 | OpenSSH | 2/2 | 1.38 | 0 | 0 | 688960 |
| mid5 | ET | 2/2 | 1.42 | 0 | 0 | 688960 |
| mid5 | mosh | 2/2 | 0.25 | 0 | 0 | 910 |
| lowbw | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1739 |
| lowbw | rsh (TCP) | 2/2 | 0.16 | 0 | 0 | 2222 |
| lowbw | OpenSSH | 2/2 | 5.99 | 0 | 0 | 688960 |
| lowbw | ET | 2/2 | 5.90 | 0 | 0 | 688960 |
| lowbw | mosh | 2/2 | 0.22 | 0 | 0 | 656 |
| verylow | rsh (UDP) | 2/2 | 0.15 | 0 | 0 | 1974 |
| verylow | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1628 |
| verylow | OpenSSH | 2/2 | 22.85 | 0 | 0 | 688960 |
| verylow | ET | 2/2 | 22.73 | 0 | 0 | 688960 |
| verylow | mosh | 2/2 | 0.27 | 0 | 0 | 808 |
| slow64k | rsh (UDP) | 2/2 | 0.22 | 0 | 0 | 1590 |
| slow64k | rsh (TCP) | 2/2 | 0.27 | 0 | 0 | 2036 |
| slow64k | OpenSSH | 0/2 | — | 2 | 0 | 213343 |
| slow64k | ET | 0/2 | — | 2 | 0 | 211752 |
| slow64k | mosh | 2/2 | 0.23 | 0 | 0 | 548 |
| mobile | rsh (UDP) | 2/2 | 0.27 | 0 | 0 | 2426 |
| mobile | rsh (TCP) | 2/2 | 0.24 | 0 | 0 | 1756 |
| mobile | OpenSSH | 2/2 | 11.80 | 0 | 0 | 688960 |
| mobile | ET | 2/2 | 11.59 | 0 | 0 | 688960 |
| mobile | mosh | 2/2 | 0.41 | 0 | 0 | 663 |
| badmobile | rsh (UDP) | 2/2 | 0.46 | 0 | 0 | 1968 |
| badmobile | rsh (TCP) | 2/2 | 0.90 | 0 | 0 | 1292 |
| badmobile | OpenSSH | 2/2 | 23.58 | 0 | 0 | 688960 |
| badmobile | ET | 2/2 | 23.84 | 0 | 0 | 688960 |
| badmobile | mosh | 2/2 | 0.74 | 0 | 0 | 497 |
| highlat | rsh (UDP) | 2/2 | 0.34 | 0 | 0 | 1732 |
| highlat | rsh (TCP) | 2/2 | 0.35 | 0 | 0 | 2189 |
| highlat | OpenSSH | 2/2 | 1.38 | 0 | 0 | 688960 |
| highlat | ET | 2/2 | 2.75 | 0 | 0 | 688960 |
| highlat | mosh | 2/2 | 0.54 | 0 | 0 | 450 |
| lossy | rsh (UDP) | 2/2 | 0.14 | 0 | 0 | 1738 |
| lossy | rsh (TCP) | 2/2 | 0.15 | 0 | 0 | 1980 |
| lossy | OpenSSH | 2/2 | 4.94 | 0 | 0 | 688960 |
| lossy | ET | 2/2 | 3.21 | 0 | 0 | 688960 |
| lossy | mosh | 2/2 | 0.35 | 0 | 0 | 887 |

Completion is the marker after `seq 1 100000`, watched for 30 s. When a case is mixed, completion time covers only completed runs; the counts remain explicit. mosh and rsh may skip intermediate output, so prompt recovery does not imply delivery of the complete byte stream.

## 9. Link changes

Each scene runs two seconds on the first link and eight seconds after the change. FPS before/after is medianed; post-change lows pool only post-change inter-frame gaps. Adaptation is the first whole-second bucket reaching 90% of that tool's own settled FPS, not time to recover 60 FPS.

### Dashboard

![Dashboard FPS and lows after each link change](docs/bench/v0.4.3/switch-dashboard.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 49.4 | 50.3 | 15.8 | 30.5 | 66 | 2.0 |
| wan → verylow | rsh (TCP) | 2/2 | 49.3 | 54.8 | 25.6 | 39.1 | 66 | 0.5 |
| wan → verylow | OpenSSH | 2/2 | 42.0 | 4.3 | 1.8 | 1.9 | 3288 | 1.0 |
| wan → verylow | ET | 2/2 | 36.6 | 4.3 | 1.9 | 2.8 | 4108 | 2.5 |
| wan → verylow | mosh | 2/2 | 16.2 | 15.0 | 7.5 | 12.6 | 84 | 0.0 |
| lan → highlat | rsh (UDP) | 2/2 | 56.9 | 45.8 | 5.6 | 29.1 | 154 | 0.5 |
| lan → highlat | rsh (TCP) | 2/2 | 39.6 | 53.1 | 16.8 | 34.1 | 154 | 0.5 |
| lan → highlat | OpenSSH | 2/2 | 55.4 | 53.9 | 23.2 | 44.8 | 152 | 1.5 |
| lan → highlat | ET | 2/2 | 55.2 | 54.1 | 18.5 | 45.2 | 152 | 1.0 |
| lan → highlat | mosh | 2/2 | 43.5 | 9.9 | 6.3 | 6.5 | 162 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 46.5 | 48.1 | 10.2 | 24.8 | 56 | 3.0 |
| lan → lowbw | rsh (TCP) | 2/2 | 43.7 | 39.7 | 16.6 | 20.5 | 58 | 1.0 |
| lan → lowbw | OpenSSH | 2/2 | 52.2 | 8.8 | 1.9 | 2.4 | 2162 | 0.0 |
| lan → lowbw | ET | 2/2 | 51.0 | 8.1 | 1.8 | 2.0 | 2650 | 0.0 |
| lan → lowbw | mosh | 2/2 | 37.0 | 18.5 | 8.1 | 13.4 | 68 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 57.7 | 53.6 | 18.5 | 45.0 | 153 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 53.6 | 28.4 | 5.4 | 7.6 | 158 | 2.0 |
| lowbw → highlat | OpenSSH | 2/2 | 23.1 | 8.1 | 3.3 | 3.3 | 3575 | 2.0 |
| lowbw → highlat | ET | 2/2 | 23.0 | 8.1 | 3.3 | 3.4 | 2131 | 2.5 |
| lowbw → highlat | mosh | 2/2 | 17.9 | 7.6 | 6.3 | 6.4 | 162 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 56.1 | 57.8 | 40.7 | 47.8 | 52 | 0.5 |
| highlat → lossy | rsh (TCP) | 2/2 | 53.2 | 40.4 | 6.6 | 19.3 | 56 | 1.5 |
| highlat → lossy | OpenSSH | 2/2 | 50.5 | 20.9 | 4.2 | 7.3 | 107 | 0.0 |
| highlat → lossy | ET | 2/2 | 25.5 | 40.0 | 7.2 | 12.5 | 53 | 0.0 |
| highlat → lossy | mosh | 2/2 | 6.3 | 13.8 | 3.1 | 8.3 | 60 | 3.0 |

### Random screen

![Random screen FPS and lows after each link change](docs/bench/v0.4.3/switch-random.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 44.7 | 4.0 | 1.0 | 2.4 | 226 | 3.5 |
| wan → verylow | rsh (TCP) | 2/2 | 42.4 | 5.5 | 2.5 | 3.9 | 398 | 2.0 |
| wan → verylow | OpenSSH | 2/2 | 40.8 | 1.6 | 2.3 | 2.3 | 6044 | 4.5 |
| wan → verylow | ET | 2/2 | 41.9 | 1.1 | 2.3 | 2.3 | 6931 | 5.0 |
| wan → verylow | mosh | 2/2 | 15.6 | 5.5 | 3.8 | 4.0 | 1360 | 1.0 |
| lan → highlat | rsh (UDP) | 2/2 | 47.4 | 45.0 | 12.1 | 24.6 | 166 | 0.0 |
| lan → highlat | rsh (TCP) | 2/2 | 45.9 | 5.4 | 2.9 | 3.2 | 277 | 1.0 |
| lan → highlat | OpenSSH | 2/2 | 48.3 | 39.6 | 4.7 | 17.1 | 594 | 3.0 |
| lan → highlat | ET | 2/2 | 50.3 | 29.8 | 3.8 | 5.5 | 664 | 2.5 |
| lan → highlat | mosh | 2/2 | 40.1 | 9.4 | 6.0 | 6.3 | 168 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 42.6 | 22.8 | 11.7 | 17.7 | 102 | 0.5 |
| lan → lowbw | rsh (TCP) | 2/2 | 53.1 | 22.6 | 8.5 | 17.3 | 139 | 1.0 |
| lan → lowbw | OpenSSH | 2/2 | 46.0 | 7.2 | 2.8 | 3.6 | 3368 | 0.5 |
| lan → lowbw | ET | 2/2 | 54.5 | 6.8 | 1.9 | 2.3 | 2552 | 0.0 |
| lan → lowbw | mosh | 2/2 | 41.6 | 14.0 | 6.6 | 8.9 | 110 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 24.5 | 47.5 | 15.1 | 29.8 | 160 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 23.1 | 13.2 | 3.2 | 4.8 | 183 | 3.0 |
| lowbw → highlat | OpenSSH | 2/2 | 9.9 | 10.4 | 3.3 | 3.7 | 3470 | 2.5 |
| lowbw → highlat | ET | 2/2 | 9.5 | 6.3 | 1.6 | 3.3 | 2338 | 2.0 |
| lowbw → highlat | mosh | 2/2 | 16.4 | 7.5 | 5.8 | 6.2 | 164 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 45.8 | 51.1 | 25.2 | 33.2 | 58 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 24.5 | 17.8 | 3.9 | 5.8 | 62 | 1.5 |
| highlat → lossy | OpenSSH | 2/2 | 33.0 | 18.9 | 4.7 | 7.7 | 214 | 0.0 |
| highlat → lossy | ET | 2/2 | 8.3 | 13.3 | 4.8 | 5.8 | 2346 | 1.0 |
| highlat → lossy | mosh | 2/2 | 5.3 | 11.6 | 2.8 | 6.3 | 64 | 3.0 |

### Coding agent TUI

![Coding agent TUI FPS and lows after each link change](docs/bench/v0.4.3/switch-agent.svg)

| Change | Tool | Runs | FPS before | FPS after | 1% low after | 5% low after | Age after ms | Adapt s |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| wan → verylow | rsh (UDP) | 2/2 | 55.8 | 57.8 | 31.2 | 48.1 | 58 | 1.0 |
| wan → verylow | rsh (TCP) | 2/2 | 56.3 | 54.9 | 17.4 | 40.8 | 58 | 1.0 |
| wan → verylow | OpenSSH | 2/2 | 52.5 | 5.8 | 4.2 | 5.2 | 3906 | 1.5 |
| wan → verylow | ET | 2/2 | 53.1 | 5.5 | 4.2 | 4.9 | 4082 | 2.0 |
| wan → verylow | mosh | 2/2 | 17.4 | 17.1 | 14.3 | 15.2 | 72 | 0.0 |
| lan → highlat | rsh (UDP) | 2/2 | 53.7 | 43.5 | 6.1 | 28.5 | 154 | 0.0 |
| lan → highlat | rsh (TCP) | 2/2 | 44.5 | 13.0 | 3.5 | 7.4 | 158 | 0.5 |
| lan → highlat | OpenSSH | 2/2 | 51.9 | 46.8 | 5.2 | 32.6 | 154 | 1.5 |
| lan → highlat | ET | 2/2 | 49.8 | 54.0 | 18.0 | 34.8 | 152 | 1.5 |
| lan → highlat | mosh | 2/2 | 40.8 | 9.4 | 2.0 | 6.4 | 162 | 0.0 |
| lan → lowbw | rsh (UDP) | 2/2 | 57.7 | 59.3 | 39.8 | 50.3 | 54 | 0.0 |
| lan → lowbw | rsh (TCP) | 2/2 | 58.6 | 42.3 | 19.2 | 20.6 | 54 | 0.0 |
| lan → lowbw | OpenSSH | 2/2 | 57.9 | 8.8 | 1.9 | 3.0 | 2120 | 0.0 |
| lan → lowbw | ET | 2/2 | 57.5 | 7.4 | 1.8 | 1.9 | 1962 | 0.0 |
| lan → lowbw | mosh | 2/2 | 42.9 | 20.2 | 16.9 | 17.5 | 64 | 0.0 |
| lowbw → highlat | rsh (UDP) | 2/2 | 57.5 | 56.4 | 34.7 | 47.8 | 152 | 1.0 |
| lowbw → highlat | rsh (TCP) | 2/2 | 57.0 | 47.4 | 14.6 | 27.4 | 152 | 3.0 |
| lowbw → highlat | OpenSSH | 2/2 | 38.6 | 8.8 | 3.4 | 3.4 | 1864 | 2.5 |
| lowbw → highlat | ET | 2/2 | 37.7 | 10.4 | 3.6 | 3.7 | 1983 | 1.5 |
| lowbw → highlat | mosh | 2/2 | 18.1 | 7.8 | 6.5 | 6.5 | 160 | 0.0 |
| highlat → lossy | rsh (UDP) | 2/2 | 57.7 | 57.8 | 45.2 | 49.3 | 52 | 1.0 |
| highlat → lossy | rsh (TCP) | 2/2 | 53.0 | 40.4 | 6.7 | 15.2 | 54 | 3.5 |
| highlat → lossy | OpenSSH | 2/2 | 56.0 | 26.9 | 5.8 | 7.6 | 85 | 0.0 |
| highlat → lossy | ET | 2/2 | 36.5 | 36.0 | 6.3 | 9.8 | 102 | 0.0 |
| highlat → lossy | mosh | 2/2 | 6.6 | 14.8 | 6.6 | 9.1 | 60 | 3.0 |

## 10. Outage, roaming, reattachment and UDP block

Two runs each on RTT 100 ms. Outage is five seconds; roaming is watched for eight seconds. Reattachment restarts the client. UDP-block connection is watched for 15 seconds.

![Recovery and connection times for connectivity events](docs/bench/v0.4.3/events.svg)

| Event | Tool | Observed | Time s | Same shell | Errors |
| --- | --- | --- | --- | --- | --- |
| After 5 s outage | rsh (UDP) | 2/2 | 0.17 | — | 0 |
| After 5 s outage | rsh (TCP) | 2/2 | 2.19 | — | 0 |
| After 5 s outage | OpenSSH | 2/2 | 5.04 | — | 0 |
| After 5 s outage | ET | 2/2 | 2.48 | — | 0 |
| After 5 s outage | mosh | 2/2 | 1.01 | — | 0 |
| After IP change | rsh (UDP) | 2/2 | 2.35 | — | 0 |
| After IP change | rsh (TCP) | 2/2 | 7.03 | — | 0 |
| After IP change | OpenSSH | 0/2 | — | — | 0 |
| After IP change | ET | 0/2 | — | — | 0 |
| After IP change | mosh | 2/2 | 3.12 | — | 0 |
| Client restart | rsh (UDP) | 2/2 | 0.56 | 2/2 | 0 |
| Client restart | rsh (TCP) | 2/2 | 2.10 | 2/2 | 0 |
| Client restart | OpenSSH | 2/2 | 1.62 | 0/2 | 0 |
| Client restart | ET | 2/2 | 2.14 | 0/2 | 0 |
| Client restart | mosh | 2/2 | 1.92 | 0/2 | 0 |
| UDP silently blocked | rsh (UDP) | 2/2 | 1.89 | — | 0 |
| UDP silently blocked | rsh (TCP) | 2/2 | 1.96 | — | 0 |
| UDP silently blocked | OpenSSH | 2/2 | 1.48 | — | 0 |
| UDP silently blocked | ET | 2/2 | 2.04 | — | 0 |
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
| UDP | 0 | Dashboard | OpenSSH | 19.72 | 1.76 | 8.33 | 315 | 2528 | 13.23 | 7.77 | 19.92 | seen |
| UDP | 0 | Dashboard | ET | 20.10 | 2.60 | 9.80 | 388 | 13589 | 18.08 | 17.57 | 31.46 | seen |
| UDP | 0 | Dashboard | mosh | 14.75 | 3.41 | 5.81 | 58 | 2113 | 0.61 | 14.30 | 10.80 | seen |
| UDP | 0 | Dashboard | rsh (UDP) | 37.53 | 4.78 | 17.24 | 51 | 1461 | 1.11 | 3.98 | 6.34 | seen |
| UDP | 0 | Random screen | OpenSSH | 12.20 | 1.17 | 4.18 | 1035 | 6632 | 14.63 | 6.77 | 17.00 | seen |
| UDP | 0 | Random screen | ET | 6.72 | 1.32 | 4.81 | 59 | 31236 | 129.63 | 48.73 | 128.24 | not seen |
| UDP | 0 | Random screen | mosh | 12.85 | 2.88 | 3.75 | 73 | 758 | 4.17 | 12.57 | 11.44 | seen |
| UDP | 0 | Random screen | rsh (UDP) | 27.45 | 2.73 | 9.01 | 61 | 1313 | 10.41 | 4.18 | 6.30 | seen |
| UDP | 0 | Coding agent TUI | OpenSSH | 32.22 | 4.17 | 17.24 | 219 | 4311 | 13.44 | 4.48 | 10.78 | seen |
| UDP | 0 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 129.12 | 48.65 | 431.62 | not seen |
| UDP | 0 | Coding agent TUI | mosh | 14.57 | 2.12 | 6.33 | 57 | 2112 | 0.34 | 9.27 | 9.97 | seen |
| UDP | 0 | Coding agent TUI | rsh (UDP) | 42.48 | 6.49 | 28.57 | 52 | 2082 | 0.63 | 3.95 | 6.27 | seen |
| UDP | 1 | Dashboard | OpenSSH | 17.60 | 2.63 | 9.35 | 440 | 12525 | 13.09 | 7.70 | 19.86 | seen |
| UDP | 1 | Dashboard | ET | 20.08 | 1.77 | 8.26 | 319 | 2475 | 15.20 | 18.34 | 484.49 | seen |
| UDP | 1 | Dashboard | mosh | 14.78 | 3.41 | 5.88 | 57 | 2106 | 0.61 | 14.66 | 20.34 | seen |
| UDP | 1 | Dashboard | rsh (UDP) | 36.65 | 4.52 | 15.38 | 49 | 1579 | 1.08 | 4.21 | 6.54 | seen |
| UDP | 1 | Random screen | OpenSSH | 14.13 | 0.95 | 4.72 | 1045 | 4180 | 17.08 | 7.70 | 19.86 | seen |
| UDP | 1 | Random screen | ET | 8.15 | 0.81 | 1.33 | 63 | 6463 | 123.48 | 52.70 | 564.57 | not seen |
| UDP | 1 | Random screen | mosh | 12.85 | 2.89 | 3.79 | 73 | 746 | 4.19 | 14.32 | 20.30 | seen |
| UDP | 1 | Random screen | rsh (UDP) | 27.93 | 2.89 | 9.26 | 60 | 1169 | 10.55 | 4.17 | 6.26 | seen |
| UDP | 1 | Coding agent TUI | OpenSSH | 33.35 | 3.42 | 14.49 | 223 | 2222 | 13.45 | 4.24 | 12.36 | seen |
| UDP | 1 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 129.22 | 50.88 | 604.95 | not seen |
| UDP | 1 | Coding agent TUI | mosh | 14.50 | 2.03 | 6.06 | 57 | 2142 | 0.34 | 9.70 | 19.03 | seen |
| UDP | 1 | Coding agent TUI | rsh (UDP) | 40.93 | 5.95 | 23.81 | 51 | 2150 | 0.60 | 4.13 | 5.95 | seen |

UDP cohort maximum replay application skew: 63.11ms.

![Moving TCP cohort FPS and lows](docs/bench/v0.4.3/moving-tcp.svg)

| Cohort | Evaluation | Scene | Tool | Avg FPS | 1% low | 5% low | Age ms | Maxgap ms | Scene RX MiB | Client RSS MiB | Server RSS MiB | End marker |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| TCP | 0 | Dashboard | OpenSSH | 20.07 | 5.03 | 10.20 | 212 | 13491 | 13.23 | 7.96 | 19.63 | seen |
| TCP | 0 | Dashboard | ET | 9.05 | 0.96 | 7.35 | 51 | 25305 | 17.72 | 23.93 | 618.71 | seen |
| TCP | 0 | Dashboard | mosh | 14.55 | 2.54 | 5.49 | 58 | 2107 | 0.60 | 13.68 | 29.18 | seen |
| TCP | 0 | Dashboard | rsh (TCP) | 29.22 | 3.41 | 10.31 | 49 | 1092 | 0.76 | 2.26 | 5.75 | seen |
| TCP | 0 | Random screen | OpenSSH | 10.05 | 0.96 | 3.30 | 56 | 15868 | 11.16 | 7.73 | 19.38 | seen |
| TCP | 0 | Random screen | ET | 20.43 | 2.46 | 10.31 | 4095 | 5275 | 23.30 | 43.93 | 642.09 | seen |
| TCP | 0 | Random screen | mosh | 12.90 | 2.88 | 3.68 | 70 | 1293 | 4.22 | 13.86 | 29.52 | seen |
| TCP | 0 | Random screen | rsh (TCP) | 21.10 | 2.14 | 6.67 | 59 | 1240 | 7.65 | 3.14 | 6.00 | seen |
| TCP | 0 | Coding agent TUI | OpenSSH | 25.90 | 8.26 | 12.99 | 224 | 7927 | 12.87 | 4.39 | 12.64 | seen |
| TCP | 0 | Coding agent TUI | ET | 31.92 | 5.26 | 14.71 | 176 | 5814 | 13.43 | 37.82 | 653.99 | seen |
| TCP | 0 | Coding agent TUI | mosh | 14.67 | 2.21 | 6.17 | 57 | 2115 | 0.34 | 9.48 | 28.19 | seen |
| TCP | 0 | Coding agent TUI | rsh (TCP) | 26.87 | 3.29 | 9.71 | 47 | 1414 | 0.36 | 3.04 | 5.73 | seen |
| TCP | 1 | Dashboard | OpenSSH | 14.98 | 1.76 | 8.47 | 355 | 21811 | 11.37 | 7.74 | 19.62 | seen |
| TCP | 1 | Dashboard | ET | 13.45 | 2.05 | 8.85 | 227 | 21934 | 11.11 | 17.18 | 669.29 | seen |
| TCP | 1 | Dashboard | mosh | 9.10 | 3.04 | 5.21 | 57 | 22406 | 0.40 | 13.48 | 38.95 | seen |
| TCP | 1 | Dashboard | rsh (TCP) | 18.00 | 2.67 | 10.87 | 47 | 21822 | 0.49 | 2.89 | 5.78 | seen |
| TCP | 1 | Random screen | OpenSSH | 10.57 | 0.96 | 3.86 | 60 | 1604 | 9.17 | 8.30 | 19.62 | seen |
| TCP | 1 | Random screen | ET | 6.45 | 0.96 | 4.29 | 58 | 31300 | 124.97 | 26.96 | 698.97 | not seen |
| TCP | 1 | Random screen | mosh | 12.97 | 2.91 | 3.88 | 69 | 745 | 4.19 | 13.37 | 38.95 | seen |
| TCP | 1 | Random screen | rsh (TCP) | 21.13 | 2.90 | 6.41 | 59 | 2630 | 7.52 | 3.17 | 5.10 | seen |
| TCP | 1 | Coding agent TUI | OpenSSH | 28.83 | 5.75 | 16.95 | 137 | 6227 | 12.72 | 4.95 | 12.59 | seen |
| TCP | 1 | Coding agent TUI | ET | 0.00 | — | — | — | 60000 | 134.15 | 31.00 | 698.39 | not seen |
| TCP | 1 | Coding agent TUI | mosh | 14.52 | 2.04 | 6.21 | 56 | 2122 | 0.34 | 9.57 | 37.25 | seen |
| TCP | 1 | Coding agent TUI | rsh (TCP) | 29.37 | 3.33 | 10.75 | 49 | 1253 | 0.40 | 3.06 | 4.92 | seen |

TCP cohort maximum replay application skew: 359775.05ms.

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
| full-suite.json | 700 | echo, flood, outage, reattach, render, roam, sessions, switch, udpblock | e740be2d928d6cd6560c96734dbf046ce8d9e48fdeea686728faec66128ca9eb |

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
