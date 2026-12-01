# Modal CI cache measurements

On 2026-12-01 we restored native Ubuntu 24.04 Modal VMs and measured the time from requesting a VM until `cargo xtask check` and `cargo nextest run --workspace --no-run` both finished. The candidate checkout changed two integration tests and CI code. The prepared seeds came from public main before any GitHub runner registration.

The workload used Rust 1.100.0, dev/test profiles with debug info and incremental compilation disabled, eight build jobs, and the same native linker selection as CI. Both architectures requested two physical CPUs and 4096 MiB with limits of twelve CPUs and 32768 MiB. The x86-64 samples used the performance-sensitive AMD pool and the Arm64 samples used the standard Neoverse V2 pool. Each treatment ran in a new VM. Placement is controlled by Modal. Hardware for each sample is in the raw output.

The Mac controller used Python 3.12 and Modal SDK 1.7.0. The seed commit was `70d1e59732adb2c250dc2259c1fbba5dff4e8383` and the measured candidate was `45434361b47a354ee6f9f8166ef50c568009ac6d`. Preparing the credential-free toolchain snapshots is a one-time prerequisite.

```sh
uv run .github/modal/runners.py prepare --images ~/.config/rvisor-ci/images.json
```

The following command reproduces the three treatments in rotating order on both architectures. The shared-directory run used benchmark commit `6633080c`, whose only layout was shared. The separate-directory run used `2bee5396`. At the latter commit `--checks shared` selects the earlier layout.

```sh
uv run .github/modal/cache_bench.py --images ~/.config/rvisor-ci/images.json --base 70d1e59732adb2c250dc2259c1fbba5dff4e8383 --revision 45434361b47a354ee6f9f8166ef50c568009ac6d --checks separate --repeats 3
```

Timing includes VM creation or restore, a readiness command, anonymous Git checkout and linker selection, repository checks and test compilation. GitHub scheduling, JIT registration, test execution, release scoreboards and billing are outside this benchmark. Each row reports the median and observed range of three samples. Concurrent experiments and placement in a shared fleet contribute noise.

| Clippy and tests | Architecture | Toolchain filesystem only | Compiled filesystem | Compiled memory |
|---|---|---:|---:|---:|
| Shared target | x86_64 | 85.7s (83.3–108.3) | 91.2s (66.2–113.7) | 66.0s (64.6–66.0) |
| Shared target | arm64 | 118.0s (112.0–123.3) | 81.8s (81.3–82.6) | 97.1s (89.0–102.8) |
| Separate targets | x86_64 | 110.6s (84.0–124.3) | 47.3s (28.1–80.9) | 13.5s (11.3–13.9) |
| Separate targets | arm64 | 115.8s (114.6–124.6) | 17.8s (17.1–18.7) | 18.7s (18.2–20.0) |

The supervisor defaults to memory on x86-64 and filesystem on Arm64 for paired templates. The x86 build-preparation ranges were disjoint in this trial, while the Arm ranges overlapped. Use separate Cargo target directories for checks and test binaries. Clippy and test compilation otherwise repeatedly rebuilt 35–36 workspace units when alternating between the two commands on x86. Each fork keeps compiled artifacts from trusted main and checks out the candidate normally. A filesystem seed is retained when the seven-day memory snapshot expires. The filesystem runner refreshes Git’s stat cache before actions/checkout performs its hard reset. In isolated restores on both architectures the reset rewrote all 1,914 tracked files without the refresh. With the refresh it rewrote zero. This keeps Cargo fingerprints valid for untouched source.

In a [real GitHub Actions memory restore](https://github.com/motivic-ai/rvisor/actions/runs/46598332679), GitHub step logs measured **1.95s on x86-64 and 3.49s on Arm64** between the two Phase 1 markers around workspace test compilation. The [toolchain-only run](https://github.com/motivic-ai/rvisor/actions/runs/46596241090) measured **53.22s and 65.65s** for that phase. The memory-restored jobs took 6m48s and 7m23s end to end. The complete ordinary jobs in the toolchain-only run took 7m56s and 8m52s. The [Blacksmith control](https://github.com/motivic-ai/rvisor/actions/runs/46593097416) took 12m56s and 20m29s on an earlier pilot revision using its normal cache settings. Full job durations use GitHub's job start and completion timestamps.


<details>
<summary>Shared target raw output</summary>

```jsonl
{"arch": "x86_64", "mode": "seed", "checkout_s": 2.632692668, "check_s": 28.796507096, "compile_tests_s": 51.53673935500001}
{"arch": "x86_64", "mode": "save-filesystem", "seconds": 3.835204832983436}
{"arch": "x86_64", "mode": "save-memory", "seconds": 5.587982166005531}
{"arch": "arm64", "mode": "seed", "checkout_s": 2.189607648, "check_s": 43.793295454, "compile_tests_s": 64.143308823}
{"arch": "arm64", "mode": "save-filesystem", "seconds": 26.09817804201157}
{"arch": "arm64", "mode": "save-memory", "seconds": 12.465447541006142}
{"arch": "x86_64", "mode": "toolchain", "iteration": 1, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 2.2157744169817306, "total_s": 108.27431862498634, "checkout_s": 22.186748605, "check_s": 32.052572162, "compile_tests_s": 51.722216092}
{"arch": "arm64", "mode": "toolchain", "iteration": 1, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.6747433749842457, "total_s": 111.9548647920019, "checkout_s": 2.398902365, "check_s": 43.440128076, "compile_tests_s": 65.330474407}
{"arch": "x86_64", "mode": "build-filesystem", "iteration": 1, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.6118255830078851, "total_s": 66.2050024580094, "checkout_s": 3.566078532, "check_s": 19.964805586, "compile_tests_s": 41.908258173}
{"arch": "x86_64", "mode": "build-memory", "iteration": 1, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.5384590409812517, "total_s": 64.64419808299863, "checkout_s": 2.9697112869999955, "check_s": 20.863629353000007, "compile_tests_s": 40.11730450899999}
{"arch": "arm64", "mode": "build-filesystem", "iteration": 1, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.7497983750072308, "total_s": 81.28852879200713, "checkout_s": 2.837315185, "check_s": 28.542756851, "compile_tests_s": 49.047655895999995}
{"arch": "arm64", "mode": "build-memory", "iteration": 1, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 1.702052333013853, "total_s": 97.12080291699385, "checkout_s": 2.917161409000016, "check_s": 31.91891445699997, "compile_tests_s": 60.30173270800003}
{"arch": "x86_64", "mode": "build-filesystem", "iteration": 2, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 1.7392102090234403, "total_s": 113.73323758400511, "checkout_s": 21.259733483, "check_s": 24.162468359, "compile_tests_s": 66.25524601400001}
{"arch": "x86_64", "mode": "build-memory", "iteration": 2, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.49142270800075494, "total_s": 66.02775500001735, "checkout_s": 3.191206582999996, "check_s": 21.115016213000004, "compile_tests_s": 41.085868856000005}
{"arch": "arm64", "mode": "build-filesystem", "iteration": 2, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.7357775830023456, "total_s": 82.62104845800786, "checkout_s": 3.27425752, "check_s": 27.87359432, "compile_tests_s": 50.648594681}
{"arch": "x86_64", "mode": "toolchain", "iteration": 2, "hardware": ["x86_64", "AMD EPYC 9655 96-Core Processor"], "ready_s": 0.7254012909834273, "total_s": 83.25166991597507, "checkout_s": 7.339748194999999, "check_s": 28.296052984, "compile_tests_s": 46.661046387999995}
{"arch": "arm64", "mode": "build-memory", "iteration": 2, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 1.4700587920087855, "total_s": 102.80085629198584, "checkout_s": 2.9147070340000027, "check_s": 33.099336821000065, "compile_tests_s": 65.01363813299997}
{"arch": "x86_64", "mode": "build-memory", "iteration": 3, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.44835116699687205, "total_s": 66.01881174999289, "checkout_s": 2.701343587000011, "check_s": 21.109230767, "compile_tests_s": 41.63014714399999}
{"arch": "arm64", "mode": "toolchain", "iteration": 2, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.857255749986507, "total_s": 118.00880033298745, "checkout_s": 2.970071941, "check_s": 45.907461969, "compile_tests_s": 68.162350472}
{"arch": "x86_64", "mode": "toolchain", "iteration": 3, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.5384396250010468, "total_s": 85.73587450000923, "checkout_s": 5.102758647, "check_s": 29.112536351, "compile_tests_s": 50.876526838000004}
{"arch": "arm64", "mode": "build-memory", "iteration": 3, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 1.3712501250265632, "total_s": 89.03847912501078, "checkout_s": 2.912400709000053, "check_s": 29.93062746299995, "compile_tests_s": 54.50551675300005}
{"arch": "x86_64", "mode": "build-filesystem", "iteration": 3, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.6297135839995462, "total_s": 91.21263920899946, "checkout_s": 2.6864067769999997, "check_s": 20.056441166, "compile_tests_s": 67.640829154}
{"arch": "arm64", "mode": "toolchain", "iteration": 3, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.9899829589994624, "total_s": 123.34934124999563, "checkout_s": 2.821958983, "check_s": 43.728416179, "compile_tests_s": 75.614142851}
{"arch": "arm64", "mode": "build-filesystem", "iteration": 3, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.6238115000014659, "total_s": 81.84608545899391, "checkout_s": 3.0349871189999997, "check_s": 29.083654957999997, "compile_tests_s": 49.00386067}
```

</details>

<details>
<summary>Separate targets raw output</summary>

```jsonl
{"arch": "x86_64", "checks": "separate", "mode": "seed", "checkout_s": 2.387327656, "check_s": 29.993808888999997, "compile_tests_s": 53.291508418}
{"arch": "x86_64", "checks": "separate", "mode": "save-filesystem", "seconds": 4.811347500013653}
{"arch": "x86_64", "checks": "separate", "mode": "save-memory", "seconds": 5.422111541003687}
{"arch": "arm64", "checks": "separate", "mode": "seed", "checkout_s": 2.275437384, "check_s": 44.282863137, "compile_tests_s": 67.15601795500001}
{"arch": "arm64", "checks": "separate", "mode": "save-filesystem", "seconds": 4.829197625018423}
{"arch": "arm64", "checks": "separate", "mode": "save-memory", "seconds": 10.612728790991241}
{"arch": "x86_64", "checks": "separate", "mode": "toolchain", "iteration": 1, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.5656694589997642, "total_s": 84.01452470899676, "checkout_s": 2.34882965, "check_s": 29.590613375, "compile_tests_s": 51.400104783}
{"arch": "x86_64", "checks": "separate", "mode": "build-filesystem", "iteration": 1, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.621436542016454, "total_s": 47.33929000000353, "checkout_s": 26.331222613, "check_s": 12.054802407, "compile_tests_s": 8.142286876999997}
{"arch": "x86_64", "checks": "separate", "mode": "build-memory", "iteration": 1, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.44259491699631326, "total_s": 13.471232207986759, "checkout_s": 2.7480472539999994, "check_s": 7.9061427099999975, "compile_tests_s": 2.2650904829999945}
{"arch": "arm64", "checks": "separate", "mode": "toolchain", "iteration": 1, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.6623584999761079, "total_s": 114.63480137498118, "checkout_s": 3.8801829860000003, "check_s": 44.863774518, "compile_tests_s": 65.105404585}
{"arch": "arm64", "checks": "separate", "mode": "build-filesystem", "iteration": 1, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.7781924590235576, "total_s": 17.754895084013697, "checkout_s": 2.942984166, "check_s": 11.678783676, "compile_tests_s": 2.209032132999999}
{"arch": "x86_64", "checks": "separate", "mode": "build-filesystem", "iteration": 2, "hardware": ["x86_64", "AMD EPYC 9655 96-Core Processor"], "ready_s": 1.162528665998252, "total_s": 28.145525750005618, "checkout_s": 6.852874581, "check_s": 7.197375205999999, "compile_tests_s": 12.719212472999999}
{"arch": "x86_64", "checks": "separate", "mode": "build-memory", "iteration": 2, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.42867008299799636, "total_s": 11.346001792000607, "checkout_s": 1.3398923000000025, "check_s": 7.56527500899999, "compile_tests_s": 1.8791962949999999}
{"arch": "arm64", "checks": "separate", "mode": "build-memory", "iteration": 1, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 1.587004250002792, "total_s": 19.9608874169935, "checkout_s": 3.0015827580000405, "check_s": 12.533571782999957, "compile_tests_s": 2.588913522000041}
{"arch": "arm64", "checks": "separate", "mode": "build-filesystem", "iteration": 2, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.7539542079903185, "total_s": 17.065164875006303, "checkout_s": 1.503058612, "check_s": 11.865521203, "compile_tests_s": 2.8369782489999995}
{"arch": "arm64", "checks": "separate", "mode": "build-memory", "iteration": 2, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 1.491778499999782, "total_s": 18.201931625022553, "checkout_s": 2.4607743849999792, "check_s": 11.832262544999992, "compile_tests_s": 2.1919303440000135}
{"arch": "x86_64", "checks": "separate", "mode": "toolchain", "iteration": 2, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 2.2607541659963317, "total_s": 124.32052270800341, "checkout_s": 37.970075738999995, "check_s": 32.922132391000005, "compile_tests_s": 51.062375656}
{"arch": "x86_64", "checks": "separate", "mode": "build-memory", "iteration": 3, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.4749182500236202, "total_s": 13.911942375008948, "checkout_s": 2.934629126999994, "check_s": 7.949170433999996, "compile_tests_s": 2.4340586930000114}
{"arch": "arm64", "checks": "separate", "mode": "toolchain", "iteration": 2, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.7726838329981547, "total_s": 115.7782552910212, "checkout_s": 2.554241604, "check_s": 43.785828631, "compile_tests_s": 68.576960426}
{"arch": "arm64", "checks": "separate", "mode": "build-memory", "iteration": 3, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 1.5516112910117954, "total_s": 18.65584150000359, "checkout_s": 3.0029217850000123, "check_s": 11.73389832800001, "compile_tests_s": 2.120816902999991}
{"arch": "x86_64", "checks": "separate", "mode": "toolchain", "iteration": 3, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 1.0203749999927823, "total_s": 110.5942926669959, "checkout_s": 27.458417454, "check_s": 30.092979427000003, "compile_tests_s": 51.79842644699999}
{"arch": "arm64", "checks": "separate", "mode": "toolchain", "iteration": 3, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.707545334007591, "total_s": 124.59057608401054, "checkout_s": 2.296492115, "check_s": 46.468570557999996, "compile_tests_s": 75.021228939}
{"arch": "arm64", "checks": "separate", "mode": "build-filesystem", "iteration": 3, "hardware": ["aarch64", "Neoverse-V2"], "ready_s": 0.6706517080019694, "total_s": 18.68125950000831, "checkout_s": 3.2010861349999997, "check_s": 11.575663849, "compile_tests_s": 3.075614800000002}
{"arch": "x86_64", "checks": "separate", "mode": "build-filesystem", "iteration": 3, "hardware": ["x86_64", "AMD EPYC 9655P 96-Core Processor"], "ready_s": 0.9617022499733139, "total_s": 80.91763591699419, "checkout_s": 10.326501008, "check_s": 7.396363574, "compile_tests_s": 62.043371842999996}
```

</details>
