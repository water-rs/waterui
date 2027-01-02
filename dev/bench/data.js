window.BENCHMARK_DATA = {
  "lastUpdate": 1798871547304,
  "repoUrl": "https://github.com/water-rs/waterui",
  "entries": {
    "WaterUI Bench (ubuntu-latest)": [
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "5e8aa7974f52d1b2a0faaa13463af3df32c20d34",
          "message": "ci: let coverage report every failure instead of stopping at the first\n\nThe coverage job ran nextest under its default profile, so fail-fast was\non: the run stopped at the first failing test and 632 of 1616 tests\nnever executed, hiding their state behind one failure (#153).\n\nIt now runs under the ci profile via NEXTEST_PROFILE, since cargo-llvm-cov\nreads a --profile flag as cargo's build profile rather than passing it\nthrough to nextest.",
          "timestamp": "2026-08-20T14:20:34-04:00",
          "tree_id": "f5baa355681468269ab4012ca17ea54540311ac6",
          "url": "https://github.com/water-rs/waterui/commit/5e8aa7974f52d1b2a0faaa13463af3df32c20d34"
        },
        "date": 1787252666220,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 347133,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 338334,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 27234,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 23540,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "fee088a9397dd9d2dbe05abd680f6ddfd10e0c0f",
          "message": "ci: record benchmark history for the platforms that produced results\n\nA bench leg that fails uploads no JSON, so the history job errored on the\nmissing file and discarded the runs that had succeeded. Windows is\ndeliberately non-gating until #152 is resolved, so that is the expected\nsteady state, not an exception.\n\nEach platform's history step now runs only when its result file exists.\nmacOS and Linux history is recorded either way; a broken platform costs\nits own series and nobody else's.",
          "timestamp": "2026-08-20T15:22:00-04:00",
          "tree_id": "0c4d547b95cc4712e8aaf2cef8ca3c3ad9347790",
          "url": "https://github.com/water-rs/waterui/commit/fee088a9397dd9d2dbe05abd680f6ddfd10e0c0f"
        },
        "date": 1787256172572,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 418210,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 409961,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 29175,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 26265,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "f14490d9eb1ef1b62f480d93886e00aa70a7e588",
          "message": "fix(browser-wpe): drop the dependency entries a CI image cannot satisfy\n\nThe first real run of the engine build got as far as installing WPE's\ndependencies and died there with exit 100, on ubuntu-22.04:\n\n    git-svn : Depends: git (< 1:2.34.1-.) but 1:2.55.0-0ppa1~ubuntu22.04.2\n    libgstreamer1.0-dev : Depends: libunwind-dev\n    E: Unable to correct problems, you have held broken packages\n\nGitHub's runner images install git from a PPA, so 22.04's git-svn can\nnever be satisfied there — and git-svn is tooling for the SVN workflow\nWebKit has retired, which nothing in this build reads. One unusable\nconvenience package was aborting the entire install.\n\nThis is the third blocker in the same script, after the missing sourced\nfile and the libbacktrace requirement, and it applies equally to the\nexisting browser-runtime-wpe job, which runs the same script on the same\nrunner. That job has never produced an artifact.",
          "timestamp": "2026-08-21T04:48:37-04:00",
          "tree_id": "12afe093f09feb6c19f47706e883cbd78c58509e",
          "url": "https://github.com/water-rs/waterui/commit/f14490d9eb1ef1b62f480d93886e00aa70a7e588"
        },
        "date": 1787304054725,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 451301,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 441538,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 35387,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 32577,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "37947d28099f2d9fce17fb08574ac66822bbb2d6",
          "message": "ci: stop the WPE workflow from failing on every webview change\n\nThe engine build cannot succeed today: ubuntu-22.04 ships GCC 11.4 and\nWebKit 2.52.5 requires 12.2, while source.toml's maximum_glibc of 2.35\nis exactly that image's glibc, so the build cannot move to a newer runner\nwithout giving up a portable artifact. Issue #155 records that and the\nthree blockers already fixed.\n\nA guaranteed red X on every webview change is worse than no signal — it\nis a signal everyone learns to ignore. Dispatch remains so the path stays\nexercisable; the weekly schedule goes with the path triggers, since it\nexisted to keep a runtime cache warm that no successful build has ever\npopulated. Both come back in the change that makes the build work.",
          "timestamp": "2026-08-21T05:49:33-04:00",
          "tree_id": "5839b2857c6d92d57f3875b0347f6d2d83431da5",
          "url": "https://github.com/water-rs/waterui/commit/37947d28099f2d9fce17fb08574ac66822bbb2d6"
        },
        "date": 1787307648769,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 470740,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 439792,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 37883,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 32727,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "2434e0ea9d7faa2c0bfae0f074b8669a16e800da",
          "message": "fix(str): make Debug print the string instead of the tagged representation\n\nStr derived Debug on a struct whose fields are a raw pointer and a length\nthat is negative whenever the string is owned, so {:?} produced\nStr { ptr: .., len: -9 }. Every other string type prints its contents,\nand this is unreadable exactly where Debug earns its keep: assertion\nfailures, tracing fields, and the {:?} of any type that holds one. It\ncost a diagnostic round trip while writing the CEF real-engine tests.\n\nNow delegates to str, with a test pinning both representations so the\nderive cannot come back.",
          "timestamp": "2026-08-21T19:31:40-04:00",
          "tree_id": "b46cea4c6bed30d3c878119495f79e96309b458f",
          "url": "https://github.com/water-rs/waterui/commit/2434e0ea9d7faa2c0bfae0f074b8669a16e800da"
        },
        "date": 1787358485827,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 383857,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 375629,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 26151,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 23367,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "1bd764b37f114b80c6dcb0a33b157a10664b308a",
          "message": "fix(cli): repin the apple backend to the current submodule\n\nThe GPU feature-pruning commit advanced the Apple submodule; the scaffold\npin follows, as the build_info guard test demands.",
          "timestamp": "2026-08-21T21:34:04-04:00",
          "tree_id": "1305fdf34ffa968815dbed30b9dc3d77ab1fe28d",
          "url": "https://github.com/water-rs/waterui/commit/1bd764b37f114b80c6dcb0a33b157a10664b308a"
        },
        "date": 1787368816046,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 462376,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 453715,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 41442,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 36458,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "1137964cc408a463bc55be3ea2e7de0060cb1be1",
          "message": "fix(ci): gate the 10-bit visual on adapter capability and unblock two red jobs\n\nThree independent reds from run 32550974672. The Coverage job's adapter\nlacks TEXTURE_FORMAT_16BIT_NORM, so the P010 color-visual export died in\nDevice::create_texture; the 10-bit visual is genuinely unrenderable there\n(the documented required_media_features contract), so the test now skips\nthat one export with a warning instead of asking wgpu for a texture the\ndevice cannot carry. The Linux-only browser-wpe lint failure wanted a\nPanics section on DmaBufFrame::with_visible_size; documented. The FFI\nHeader job finished its work but was killed by its own 30-minute cap on a\ncache-miss day (30m21s); raised to 45. Also records the no-silent-waits\nrule in AGENTS.md: waiters emit a heartbeat or re-arm within ~50 minutes\nbecause the prompt cache TTL is one hour.",
          "timestamp": "2026-08-22T01:11:36-04:00",
          "tree_id": "eaf59144c927241fc0785a4f44bc3074a2fa2262",
          "url": "https://github.com/water-rs/waterui/commit/1137964cc408a463bc55be3ea2e7de0060cb1be1"
        },
        "date": 1787376966772,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 594870,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 543409,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 41749,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 37148,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "e436ee0db0e42bba0e43754fc1dc26540e80ac5f",
          "message": "style(graphics): wrap the scene-engine capability doc to rustfmt's liking",
          "timestamp": "2026-08-22T06:18:15-04:00",
          "tree_id": "a85823a55c4147291e38578e55c020a7b97c8cf2",
          "url": "https://github.com/water-rs/waterui/commit/e436ee0db0e42bba0e43754fc1dc26540e80ac5f"
        },
        "date": 1787397723398,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 444620,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 439443,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 34365,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 31479,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "04ed5ab566eafcc707f7f56eb8ffb969e16fbd18",
          "message": "chore(cli): repin the android backend to the split-pane fix",
          "timestamp": "2026-08-23T06:14:50Z",
          "url": "https://github.com/water-rs/waterui/commit/04ed5ab566eafcc707f7f56eb8ffb969e16fbd18"
        },
        "date": 1787468693483,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 456985,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 448014,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 39154,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35882,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "f63a8849bf2789abc192ca3124f806de0172f5b4",
          "message": "chore(ffi): regenerate the C header after the doc-comment cleanup\n\ncbindgen carries Rust doc comments straight into `waterui.h`, so\nbackticking the generics in them — done so rustdoc would stop reading\n`Metadata<Environment>` as an unclosed HTML tag — changed the generated\nheader too. All three copies move together, and the pins follow.\n\nThe header check is what caught this, which is exactly its job: the\nrustdoc cleanup edited five files under `ffi/` and I did not regenerate.",
          "timestamp": "2026-08-24T07:17:34Z",
          "url": "https://github.com/water-rs/waterui/commit/f63a8849bf2789abc192ca3124f806de0172f5b4"
        },
        "date": 1787557311061,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 462646,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 457408,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 39106,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35314,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "611d807a69a841dfe6dd7aab650deb1aa669f666",
          "message": "fix(hydrolysis): reclaim GPU memory after the renderer is gone, not before\n\nThe previous attempt put the reclaim in `OffscreenSurface`'s own drop, where\nit cannot do its job: `RuntimeWindow` declares its platform window before its\nrenderer, fields drop in declaration order, so the surface goes first and the\npoll runs while Vello still holds every pipeline and buffer it allocated.\nWindows kept running out of memory in the perf probe, which builds and drops\n278 runtimes on one device.\n\n`OffscreenGpuContext::reclaim` is now explicit, and `HeadlessRuntime` holds a\nguard declared after everything that owns GPU resources — the same reason\n`_executor_teardown` sits where it does — so the device is asked to release a\nruntime's allocations once that runtime is entirely gone. `TestHost::render`\ndrops its renderer and window and reclaims before returning, so a host that\nrenders repeatedly does not accumulate either.\n\nThe surface keeps its own reclaim for a bare surface with no renderer above\nit; that is all it can see from there.\n\nWindows was down to this one test: 1683 passed, 1 failed. Locally 41 tests\npass and the probe reports the same ratios in 22s.",
          "timestamp": "2026-08-25T04:39:57Z",
          "url": "https://github.com/water-rs/waterui/commit/611d807a69a841dfe6dd7aab650deb1aa669f666"
        },
        "date": 1787642680055,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 448189,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 443415,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 38067,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 33610,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "cca2121dd858429296cbac21a77c9ea5b9d023b8",
          "message": "ci: cap how many wgpu devices Windows creates at once\n\n`selected_tooltip_exposes_accessibility_labels` failed in `request_device`\nwith `Core(Device(OutOfMemory))`, exhausting all three retries, and its\nneighbours in the same file were reported flaky in the same run — passing\nonly on a retry. Tests that fail when run beside others and pass when run\nagain are not broken tests; they are tests at a resource limit.\n\nThe resource is wgpu devices. Nearly every test package mounts a\n`waterui-testing` host and each host requests its own device, so nextest's\ndefault of one test per core means four live devices. `windows-latest` has\nno GPU, so all four are WARP devices sharing the machine's 16 GB, and the\nsuite ran out.\n\nCapped at two on Windows through a test group, which is the only way to\nexpress this per-platform — `test-threads` is profile-wide. Every test still\nruns; the peak number of live WARP devices halves. Confirmed inert\nelsewhere: `nextest show-config test-groups` reports \"(no matches)\" on\nmacOS, and the Linux runners rasterize on llvmpipe, which is far cheaper per\ndevice.\n\nThis lengthens the Windows job. That is the cost of a runner with no GPU,\nand it buys a result that means something.",
          "timestamp": "2026-08-25T17:41:55Z",
          "url": "https://github.com/water-rs/waterui/commit/cca2121dd858429296cbac21a77c9ea5b9d023b8"
        },
        "date": 1787729079452,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 468813,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 454117,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 40384,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35690,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "cf9ad72aac303f6a7eab0ea0b8c695e93184f16d",
          "message": "chore: record the WaterKit licence texts",
          "timestamp": "2026-08-27T18:03:01Z",
          "url": "https://github.com/water-rs/waterui/commit/cf9ad72aac303f6a7eab0ea0b8c695e93184f16d"
        },
        "date": 1787853872578,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 349818,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 329477,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 20400,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 19320,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "57535ef91f8aa0d740ea67420e967c3f0566b3f4",
          "message": "fix(browser-cef): document the Windows sandbox unsafe blocks\n\nThe Windows-only cfg block was never compiled by the macOS lint passes,\nso these three calls escaped the CEF C-ABI safety-comment cleanup; the\nWindows workspace clippy leg now compiles browser-cef through the C1\nexample dependencies and rejects them.\n\nClaude-Session: https://claude.ai/code/session_01XwLTWGKnqhKDu4ym3qEobm",
          "timestamp": "2026-08-28T12:03:47Z",
          "url": "https://github.com/water-rs/waterui/commit/57535ef91f8aa0d740ea67420e967c3f0566b3f4"
        },
        "date": 1787943104487,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 346099,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 324275,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 23860,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 19891,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788008293219,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 370114,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 364978,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 23414,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 22259,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788088409686,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 464664,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 453358,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 40739,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 34371,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788178971888,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 463610,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 453066,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 39579,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35294,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788260327983,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 462021,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 446654,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 39772,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 36273,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ce31ee685c242b052555d89dd8b064c40f3eba95",
          "message": "Merge pull request #242 from water-rs/agent/hydrolysis-scene-engine-per-adapter-v2\n\nfix(hydrolysis): keep materialized views out of the address-keyed measure cache",
          "timestamp": "2026-09-02T09:22:39Z",
          "url": "https://github.com/water-rs/waterui/commit/ce31ee685c242b052555d89dd8b064c40f3eba95"
        },
        "date": 1788348298544,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 354479,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 329902,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 21205,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 19264,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4623c37038814dbc2d2314061a32b7a968b8980d",
          "message": "Merge pull request #293 from water-rs/agent/kit-pin-waterkit-dev\n\nbuild(kit): pin waterkit at dev, where the tracked-and-ignored Info.plist is fixed",
          "timestamp": "2026-09-03T09:58:00Z",
          "url": "https://github.com/water-rs/waterui/commit/4623c37038814dbc2d2314061a32b7a968b8980d"
        },
        "date": 1788434071109,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 452903,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 439517,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 33174,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 31960,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d85894817a4806b6e39ef9876d3510fdfb336d80",
          "message": "Merge pull request #317 from water-rs/agent/ci-audit-prebuilt\n\nci: install cargo-audit prebuilt instead of compiling it on every run",
          "timestamp": "2026-09-04T00:05:38Z",
          "url": "https://github.com/water-rs/waterui/commit/d85894817a4806b6e39ef9876d3510fdfb336d80"
        },
        "date": 1788520250991,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 452093,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 447713,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 38165,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 33997,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c7e196ae65e78256003e1666018b575ce94ff972",
          "message": "Merge pull request #346 from water-rs/agent/failure-report-diagnostics\n\nfix(cli): report the diagnostics a failed command's tail elides",
          "timestamp": "2026-09-05T08:49:35Z",
          "url": "https://github.com/water-rs/waterui/commit/c7e196ae65e78256003e1666018b575ce94ff972"
        },
        "date": 1788604799112,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 466304,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 451454,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 33927,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 32468,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "5efdd361dc48c2a808b008a52d2e9cf580ce7202",
          "message": "Merge pull request #364 from water-rs/agent/hybrid-image-brush-319\n\nci(coverage): install the Vulkan software driver the GPU tests need",
          "timestamp": "2026-09-06T07:37:59Z",
          "url": "https://github.com/water-rs/waterui/commit/5efdd361dc48c2a808b008a52d2e9cf580ce7202"
        },
        "date": 1788690633180,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 172652,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 169561,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 34559,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 33372,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d8255fe6c623cdc669e2bf1e07fa456e9cdf58ee",
          "message": "Merge pull request #400 from water-rs/agent/dep-check-submodules-195\n\nfix(ci): check out submodules in the dependency check and fail on tooling errors",
          "timestamp": "2026-09-07T10:11:08Z",
          "url": "https://github.com/water-rs/waterui/commit/d8255fe6c623cdc669e2bf1e07fa456e9cdf58ee"
        },
        "date": 1788781119718,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 176007,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 168576,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 34139,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 32163,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "686eef60ba2359c4399f5aaf4c7bf76638b321bc",
          "message": "Merge pull request #445 from water-rs/agent/dependency-bumps-405\n\nbuild(deps): take the outstanding independent dependency releases",
          "timestamp": "2026-09-08T09:44:33Z",
          "url": "https://github.com/water-rs/waterui/commit/686eef60ba2359c4399f5aaf4c7bf76638b321bc"
        },
        "date": 1788865113198,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 167065,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 165333,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 38179,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 33695,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b37d3b835624d9087a379020d96022afa3dca9bd",
          "message": "Merge pull request #445 from water-rs/agent/dependency-bumps-405\n\nbuild(deps): take the outstanding independent dependency releases",
          "timestamp": "2026-09-08T09:44:33Z",
          "url": "https://github.com/water-rs/waterui/commit/b37d3b835624d9087a379020d96022afa3dca9bd"
        },
        "date": 1788951726184,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 163941,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 161599,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 37699,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 34181,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4abe06f084ea363d4b7969802bbb83ecf9a8b643",
          "message": "Merge pull request #527 from water-rs/agent/ffi-header-job-526\n\nci(ffi): build the header generator outside the framework graph and cache its expansion",
          "timestamp": "2026-09-10T06:05:37Z",
          "url": "https://github.com/water-rs/waterui/commit/4abe06f084ea363d4b7969802bbb83ecf9a8b643"
        },
        "date": 1789037813592,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 173662,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 171396,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 40229,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35518,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8478096f9eba3745cc0bca6e476ff7714dede57a",
          "message": "ci(release): give the CLI binary legs the tools they build with (#541)\n\n* ci(release): give the CLI binary legs the tools they build with\n\nThe `waterui-cli-v0.2.0` release built one binary out of eight, so\n`Upload Release Assets` was skipped and the release carries no download.\nThree separate pre-existing gaps in this workflow, one per platform:\n\n* Linux legs never install the workspace's native libraries, so\n  `cros-libva`'s build script stops with \"libva is not found\"; the\n  aarch64 leg failed a second way, cross-compiling from x86_64 with a\n  pkg-config that has no cross configuration. Both legs now run the same\n  `setup-linux-deps` every other Linux job runs, and aarch64 builds\n  natively on `ubuntu-24.04-arm` instead of cross-compiling.\n* Windows images ship no `dxc`, so `filtrate`'s shader compilation fails\n  with \"unable to execute dxc: program not found\" on both Windows legs.\n  Install it the way `windows.yml` and `bench.yml` already do.\n* `refresh-apt-index` names 24.04's deb822 `ubuntu.sources`\n  unconditionally. The WPE runtime legs run on 22.04, where that file\n  does not exist: apt then resolves an empty index, reports every\n  package as unlocatable, and `setup-linux-deps` aborts. Pick the file\n  the runner actually has, and fail loudly when it has neither.\n\nFixes #540\n\n* build(kit): take the half-precision decode fix that unblocks Intel macOS\n\nThe `x86_64-apple-darwin` leg of the CLI release failed in the codec\nkit's Swift sources: `Float16` is unavailable when targeting x86_64\nmacOS, so the same file that compiles on Apple silicon does not compile\nfor Intel. water-rs/waterkit#52 widens those pixels arithmetically and\nis merged; this moves the submodule onto it.",
          "timestamp": "2026-09-11T10:48:18Z",
          "url": "https://github.com/water-rs/waterui/commit/8478096f9eba3745cc0bca6e476ff7714dede57a"
        },
        "date": 1789124065233,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 127665,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 124917,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 29051,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 25627,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ff78fa8ee28aa297d5c280c61dda23e62ba8e0eb",
          "message": "Merge pull request #581 from water-rs/chore/backend-pins-579\n\nbuild(backends): pin the merged backend dev heads",
          "timestamp": "2026-09-12T07:35:37Z",
          "url": "https://github.com/water-rs/waterui/commit/ff78fa8ee28aa297d5c280c61dda23e62ba8e0eb"
        },
        "date": 1789209020248,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 147530,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 143745,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 30883,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 27608,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c0dbd3d1bcb7a9aac8f2c1591621c5cbccbacfbd",
          "message": "feat(a11y): add the Dialog accessibility role (#653)\n\n* feat(a11y): add the Dialog accessibility role\n\nModal surfaces need distinct semantics from a plain group. Adds the\nrole to the shared enum, FFI code 29, the GTK/accesskit mappings, and\nthe Apple/Android decode tables.\n\n* chore: deduplicate darling in the lockfile\n\n* feat(backend-core)!: add a shadow primitive to DrawContext\n\nElevated chrome (menus, dialogs, picker popups) could not cast shadows:\nthe trait only fills and strokes. Adds draw_shadow so a theme can cast a\nblurred shadow that follows the surface's corner radii. Implementors\ngain a required method — hydrolysis and the theme test doubles provide\ntheirs in their own repositories.\n\n* build: pin the backend implementations carrying draw_shadow",
          "timestamp": "2026-09-13T11:16:46Z",
          "url": "https://github.com/water-rs/waterui/commit/c0dbd3d1bcb7a9aac8f2c1591621c5cbccbacfbd"
        },
        "date": 1789299760783,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 145683,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 143159,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 31286,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 27129,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "51524e240644547bec3059e2e0c5132a22f34262",
          "message": "Merge pull request #853 from water-rs/feat/run-env-flag\n\nfeat(cli): forward --env KEY=VALUE to the launched app",
          "timestamp": "2026-09-14T10:44:05Z",
          "url": "https://github.com/water-rs/waterui/commit/51524e240644547bec3059e2e0c5132a22f34262"
        },
        "date": 1789386138081,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 133275,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 122588,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22160,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 20861,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1797834801515,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1954625,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1932829,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22811,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 18560,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1797920577302,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 2681241,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 2487753,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 30783,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 25315,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798006794807,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 2597347,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 2475639,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 30714,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 24644,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798093919899,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1559163,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1386658,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 12061,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 10666,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798180194478,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 2838781,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 2779658,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 26175,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 22924,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798266446508,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1597396,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1454305,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 18267,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 15140,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798352059719,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 2688302,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 2539028,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 32174,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 27401,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798438730046,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1908311,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1886722,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22362,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 18495,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798526407024,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1507025,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1422581,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 13400,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 11497,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "811ee23ba550aa4cc95828c162c5f8e1b4cbf4b5",
          "message": "Merge pull request #6087 from water-rs/fix/macos-metal-resume\n\nPace macOS Metal surfaces from their window display link",
          "timestamp": "2026-12-30T06:20:55Z",
          "url": "https://github.com/water-rs/waterui/commit/811ee23ba550aa4cc95828c162c5f8e1b4cbf4b5"
        },
        "date": 1798612685983,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 2574772,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 2520119,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 32330,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 26601,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3306859c7824490e78a8553237e63c84a00da831",
          "message": "Merge pull request #6094 from water-rs/perf/display-pulse\n\nDeliver animation frames to active, visible views",
          "timestamp": "2026-12-30T20:40:56Z",
          "url": "https://github.com/water-rs/waterui/commit/3306859c7824490e78a8553237e63c84a00da831"
        },
        "date": 1798699069815,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1957681,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1916186,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 20587,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 18064,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "326a1cbe4c166dd5d4a3faa7ec5b956ee38fb1e0",
          "message": "Merge pull request #6096 from water-rs/perf/shared-metal-uploads\n\nperf(graphics): use direct frame uploads on shared integrated Metal devices",
          "timestamp": "2027-01-01T01:23:44Z",
          "url": "https://github.com/water-rs/waterui/commit/326a1cbe4c166dd5d4a3faa7ec5b956ee38fb1e0"
        },
        "date": 1798785177602,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 2075392,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 2002351,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 26022,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 21877,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a2f56d3d694c3ee7bfd0741afb3091d7c1d7222b",
          "message": "Merge pull request #6098 from water-rs/perf/clipped-leaf-rollback\n\nAvoid copying earlier draw ranges for every clipped leaf",
          "timestamp": "2027-01-01T10:23:47Z",
          "url": "https://github.com/water-rs/waterui/commit/a2f56d3d694c3ee7bfd0741afb3091d7c1d7222b"
        },
        "date": 1798871538628,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1920899,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 1886580,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 21998,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 18204,
            "unit": "us"
          }
        ]
      }
    ],
    "WaterUI Bench (macos-latest)": [
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "5e8aa7974f52d1b2a0faaa13463af3df32c20d34",
          "message": "ci: let coverage report every failure instead of stopping at the first\n\nThe coverage job ran nextest under its default profile, so fail-fast was\non: the run stopped at the first failing test and 632 of 1616 tests\nnever executed, hiding their state behind one failure (#153).\n\nIt now runs under the ci profile via NEXTEST_PROFILE, since cargo-llvm-cov\nreads a --profile flag as cargo's build profile rather than passing it\nthrough to nextest.",
          "timestamp": "2026-08-20T14:20:34-04:00",
          "tree_id": "f5baa355681468269ab4012ca17ea54540311ac6",
          "url": "https://github.com/water-rs/waterui/commit/5e8aa7974f52d1b2a0faaa13463af3df32c20d34"
        },
        "date": 1787252669329,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 697479,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 546564,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 15980,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 12572,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "fee088a9397dd9d2dbe05abd680f6ddfd10e0c0f",
          "message": "ci: record benchmark history for the platforms that produced results\n\nA bench leg that fails uploads no JSON, so the history job errored on the\nmissing file and discarded the runs that had succeeded. Windows is\ndeliberately non-gating until #152 is resolved, so that is the expected\nsteady state, not an exception.\n\nEach platform's history step now runs only when its result file exists.\nmacOS and Linux history is recorded either way; a broken platform costs\nits own series and nobody else's.",
          "timestamp": "2026-08-20T15:22:00-04:00",
          "tree_id": "0c4d547b95cc4712e8aaf2cef8ca3c3ad9347790",
          "url": "https://github.com/water-rs/waterui/commit/fee088a9397dd9d2dbe05abd680f6ddfd10e0c0f"
        },
        "date": 1787256174897,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 766946,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 523362,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22823,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 15876,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "f14490d9eb1ef1b62f480d93886e00aa70a7e588",
          "message": "fix(browser-wpe): drop the dependency entries a CI image cannot satisfy\n\nThe first real run of the engine build got as far as installing WPE's\ndependencies and died there with exit 100, on ubuntu-22.04:\n\n    git-svn : Depends: git (< 1:2.34.1-.) but 1:2.55.0-0ppa1~ubuntu22.04.2\n    libgstreamer1.0-dev : Depends: libunwind-dev\n    E: Unable to correct problems, you have held broken packages\n\nGitHub's runner images install git from a PPA, so 22.04's git-svn can\nnever be satisfied there — and git-svn is tooling for the SVN workflow\nWebKit has retired, which nothing in this build reads. One unusable\nconvenience package was aborting the entire install.\n\nThis is the third blocker in the same script, after the missing sourced\nfile and the libbacktrace requirement, and it applies equally to the\nexisting browser-runtime-wpe job, which runs the same script on the same\nrunner. That job has never produced an artifact.",
          "timestamp": "2026-08-21T04:48:37-04:00",
          "tree_id": "12afe093f09feb6c19f47706e883cbd78c58509e",
          "url": "https://github.com/water-rs/waterui/commit/f14490d9eb1ef1b62f480d93886e00aa70a7e588"
        },
        "date": 1787304057152,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 684849,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 564734,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 24317,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16268,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "37947d28099f2d9fce17fb08574ac66822bbb2d6",
          "message": "ci: stop the WPE workflow from failing on every webview change\n\nThe engine build cannot succeed today: ubuntu-22.04 ships GCC 11.4 and\nWebKit 2.52.5 requires 12.2, while source.toml's maximum_glibc of 2.35\nis exactly that image's glibc, so the build cannot move to a newer runner\nwithout giving up a portable artifact. Issue #155 records that and the\nthree blockers already fixed.\n\nA guaranteed red X on every webview change is worse than no signal — it\nis a signal everyone learns to ignore. Dispatch remains so the path stays\nexercisable; the weekly schedule goes with the path triggers, since it\nexisted to keep a runtime cache warm that no successful build has ever\npopulated. Both come back in the change that makes the build work.",
          "timestamp": "2026-08-21T05:49:33-04:00",
          "tree_id": "5839b2857c6d92d57f3875b0347f6d2d83431da5",
          "url": "https://github.com/water-rs/waterui/commit/37947d28099f2d9fce17fb08574ac66822bbb2d6"
        },
        "date": 1787307650753,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 675384,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 512698,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 16916,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 13310,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "2434e0ea9d7faa2c0bfae0f074b8669a16e800da",
          "message": "fix(str): make Debug print the string instead of the tagged representation\n\nStr derived Debug on a struct whose fields are a raw pointer and a length\nthat is negative whenever the string is owned, so {:?} produced\nStr { ptr: .., len: -9 }. Every other string type prints its contents,\nand this is unreadable exactly where Debug earns its keep: assertion\nfailures, tracing fields, and the {:?} of any type that holds one. It\ncost a diagnostic round trip while writing the CEF real-engine tests.\n\nNow delegates to str, with a test pinning both representations so the\nderive cannot come back.",
          "timestamp": "2026-08-21T19:31:40-04:00",
          "tree_id": "b46cea4c6bed30d3c878119495f79e96309b458f",
          "url": "https://github.com/water-rs/waterui/commit/2434e0ea9d7faa2c0bfae0f074b8669a16e800da"
        },
        "date": 1787358488133,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 713145,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 551368,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22427,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 15876,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "1bd764b37f114b80c6dcb0a33b157a10664b308a",
          "message": "fix(cli): repin the apple backend to the current submodule\n\nThe GPU feature-pruning commit advanced the Apple submodule; the scaffold\npin follows, as the build_info guard test demands.",
          "timestamp": "2026-08-21T21:34:04-04:00",
          "tree_id": "1305fdf34ffa968815dbed30b9dc3d77ab1fe28d",
          "url": "https://github.com/water-rs/waterui/commit/1bd764b37f114b80c6dcb0a33b157a10664b308a"
        },
        "date": 1787368818468,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 704136,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 572847,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 19556,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16020,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "1137964cc408a463bc55be3ea2e7de0060cb1be1",
          "message": "fix(ci): gate the 10-bit visual on adapter capability and unblock two red jobs\n\nThree independent reds from run 32550974672. The Coverage job's adapter\nlacks TEXTURE_FORMAT_16BIT_NORM, so the P010 color-visual export died in\nDevice::create_texture; the 10-bit visual is genuinely unrenderable there\n(the documented required_media_features contract), so the test now skips\nthat one export with a warning instead of asking wgpu for a texture the\ndevice cannot carry. The Linux-only browser-wpe lint failure wanted a\nPanics section on DmaBufFrame::with_visible_size; documented. The FFI\nHeader job finished its work but was killed by its own 30-minute cap on a\ncache-miss day (30m21s); raised to 45. Also records the no-silent-waits\nrule in AGENTS.md: waiters emit a heartbeat or re-arm within ~50 minutes\nbecause the prompt cache TTL is one hour.",
          "timestamp": "2026-08-22T01:11:36-04:00",
          "tree_id": "eaf59144c927241fc0785a4f44bc3074a2fa2262",
          "url": "https://github.com/water-rs/waterui/commit/1137964cc408a463bc55be3ea2e7de0060cb1be1"
        },
        "date": 1787376969497,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 583060,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 454977,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 14101,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 11871,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "committer": {
            "email": "me@lexo.cool",
            "name": "Lexo Liu",
            "username": "lexoliu"
          },
          "distinct": true,
          "id": "e436ee0db0e42bba0e43754fc1dc26540e80ac5f",
          "message": "style(graphics): wrap the scene-engine capability doc to rustfmt's liking",
          "timestamp": "2026-08-22T06:18:15-04:00",
          "tree_id": "a85823a55c4147291e38578e55c020a7b97c8cf2",
          "url": "https://github.com/water-rs/waterui/commit/e436ee0db0e42bba0e43754fc1dc26540e80ac5f"
        },
        "date": 1787397725598,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 541779,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 453571,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 15700,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14078,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "04ed5ab566eafcc707f7f56eb8ffb969e16fbd18",
          "message": "chore(cli): repin the android backend to the split-pane fix",
          "timestamp": "2026-08-23T06:14:50Z",
          "url": "https://github.com/water-rs/waterui/commit/04ed5ab566eafcc707f7f56eb8ffb969e16fbd18"
        },
        "date": 1787468695830,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 650091,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 537027,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 20726,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 15428,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "f63a8849bf2789abc192ca3124f806de0172f5b4",
          "message": "chore(ffi): regenerate the C header after the doc-comment cleanup\n\ncbindgen carries Rust doc comments straight into `waterui.h`, so\nbackticking the generics in them — done so rustdoc would stop reading\n`Metadata<Environment>` as an unclosed HTML tag — changed the generated\nheader too. All three copies move together, and the pins follow.\n\nThe header check is what caught this, which is exactly its job: the\nrustdoc cleanup edited five files under `ffi/` and I did not regenerate.",
          "timestamp": "2026-08-24T07:17:34Z",
          "url": "https://github.com/water-rs/waterui/commit/f63a8849bf2789abc192ca3124f806de0172f5b4"
        },
        "date": 1787557314227,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1054892,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 674588,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 18807,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14905,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "611d807a69a841dfe6dd7aab650deb1aa669f666",
          "message": "fix(hydrolysis): reclaim GPU memory after the renderer is gone, not before\n\nThe previous attempt put the reclaim in `OffscreenSurface`'s own drop, where\nit cannot do its job: `RuntimeWindow` declares its platform window before its\nrenderer, fields drop in declaration order, so the surface goes first and the\npoll runs while Vello still holds every pipeline and buffer it allocated.\nWindows kept running out of memory in the perf probe, which builds and drops\n278 runtimes on one device.\n\n`OffscreenGpuContext::reclaim` is now explicit, and `HeadlessRuntime` holds a\nguard declared after everything that owns GPU resources — the same reason\n`_executor_teardown` sits where it does — so the device is asked to release a\nruntime's allocations once that runtime is entirely gone. `TestHost::render`\ndrops its renderer and window and reclaims before returning, so a host that\nrenders repeatedly does not accumulate either.\n\nThe surface keeps its own reclaim for a bare surface with no renderer above\nit; that is all it can see from there.\n\nWindows was down to this one test: 1683 passed, 1 failed. Locally 41 tests\npass and the probe reports the same ratios in 22s.",
          "timestamp": "2026-08-25T04:39:57Z",
          "url": "https://github.com/water-rs/waterui/commit/611d807a69a841dfe6dd7aab650deb1aa669f666"
        },
        "date": 1787642682613,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 945214,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 591835,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 23568,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16968,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "cca2121dd858429296cbac21a77c9ea5b9d023b8",
          "message": "ci: cap how many wgpu devices Windows creates at once\n\n`selected_tooltip_exposes_accessibility_labels` failed in `request_device`\nwith `Core(Device(OutOfMemory))`, exhausting all three retries, and its\nneighbours in the same file were reported flaky in the same run — passing\nonly on a retry. Tests that fail when run beside others and pass when run\nagain are not broken tests; they are tests at a resource limit.\n\nThe resource is wgpu devices. Nearly every test package mounts a\n`waterui-testing` host and each host requests its own device, so nextest's\ndefault of one test per core means four live devices. `windows-latest` has\nno GPU, so all four are WARP devices sharing the machine's 16 GB, and the\nsuite ran out.\n\nCapped at two on Windows through a test group, which is the only way to\nexpress this per-platform — `test-threads` is profile-wide. Every test still\nruns; the peak number of live WARP devices halves. Confirmed inert\nelsewhere: `nextest show-config test-groups` reports \"(no matches)\" on\nmacOS, and the Linux runners rasterize on llvmpipe, which is far cheaper per\ndevice.\n\nThis lengthens the Windows job. That is the cost of a runner with no GPU,\nand it buys a result that means something.",
          "timestamp": "2026-08-25T17:41:55Z",
          "url": "https://github.com/water-rs/waterui/commit/cca2121dd858429296cbac21a77c9ea5b9d023b8"
        },
        "date": 1787729082039,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 659033,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 505557,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 20485,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14676,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "cf9ad72aac303f6a7eab0ea0b8c695e93184f16d",
          "message": "chore: record the WaterKit licence texts",
          "timestamp": "2026-08-27T18:03:01Z",
          "url": "https://github.com/water-rs/waterui/commit/cf9ad72aac303f6a7eab0ea0b8c695e93184f16d"
        },
        "date": 1787853875139,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 789356,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 595699,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 30740,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 20731,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "57535ef91f8aa0d740ea67420e967c3f0566b3f4",
          "message": "fix(browser-cef): document the Windows sandbox unsafe blocks\n\nThe Windows-only cfg block was never compiled by the macOS lint passes,\nso these three calls escaped the CEF C-ABI safety-comment cleanup; the\nWindows workspace clippy leg now compiles browser-cef through the C1\nexample dependencies and rejects them.\n\nClaude-Session: https://claude.ai/code/session_01XwLTWGKnqhKDu4ym3qEobm",
          "timestamp": "2026-08-28T12:03:47Z",
          "url": "https://github.com/water-rs/waterui/commit/57535ef91f8aa0d740ea67420e967c3f0566b3f4"
        },
        "date": 1787943107704,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 928130,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 629865,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 21256,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16078,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788008296544,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 862402,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 591087,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 26125,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 17965,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788088413438,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 912177,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 619075,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 18708,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14558,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788178976384,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1102022,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 673375,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 27467,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 18341,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788260332205,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 575103,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 493072,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 23237,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16006,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ce31ee685c242b052555d89dd8b064c40f3eba95",
          "message": "Merge pull request #242 from water-rs/agent/hydrolysis-scene-engine-per-adapter-v2\n\nfix(hydrolysis): keep materialized views out of the address-keyed measure cache",
          "timestamp": "2026-09-02T09:22:39Z",
          "url": "https://github.com/water-rs/waterui/commit/ce31ee685c242b052555d89dd8b064c40f3eba95"
        },
        "date": 1788348301434,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 1188943,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 737629,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 25468,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 17700,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4623c37038814dbc2d2314061a32b7a968b8980d",
          "message": "Merge pull request #293 from water-rs/agent/kit-pin-waterkit-dev\n\nbuild(kit): pin waterkit at dev, where the tracked-and-ignored Info.plist is fixed",
          "timestamp": "2026-09-03T09:58:00Z",
          "url": "https://github.com/water-rs/waterui/commit/4623c37038814dbc2d2314061a32b7a968b8980d"
        },
        "date": 1788434075189,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 709635,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 564816,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 23744,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16138,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d85894817a4806b6e39ef9876d3510fdfb336d80",
          "message": "Merge pull request #317 from water-rs/agent/ci-audit-prebuilt\n\nci: install cargo-audit prebuilt instead of compiling it on every run",
          "timestamp": "2026-09-04T00:05:38Z",
          "url": "https://github.com/water-rs/waterui/commit/d85894817a4806b6e39ef9876d3510fdfb336d80"
        },
        "date": 1788520254530,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 973552,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 628214,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 26508,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 17520,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c7e196ae65e78256003e1666018b575ce94ff972",
          "message": "Merge pull request #346 from water-rs/agent/failure-report-diagnostics\n\nfix(cli): report the diagnostics a failed command's tail elides",
          "timestamp": "2026-09-05T08:49:35Z",
          "url": "https://github.com/water-rs/waterui/commit/c7e196ae65e78256003e1666018b575ce94ff972"
        },
        "date": 1788604801967,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 765081,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 590766,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 25363,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 19193,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "5efdd361dc48c2a808b008a52d2e9cf580ce7202",
          "message": "Merge pull request #364 from water-rs/agent/hybrid-image-brush-319\n\nci(coverage): install the Vulkan software driver the GPU tests need",
          "timestamp": "2026-09-06T07:37:59Z",
          "url": "https://github.com/water-rs/waterui/commit/5efdd361dc48c2a808b008a52d2e9cf580ce7202"
        },
        "date": 1788690635838,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 116790,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 90843,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 14429,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 12417,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d8255fe6c623cdc669e2bf1e07fa456e9cdf58ee",
          "message": "Merge pull request #400 from water-rs/agent/dep-check-submodules-195\n\nfix(ci): check out submodules in the dependency check and fail on tooling errors",
          "timestamp": "2026-09-07T10:11:08Z",
          "url": "https://github.com/water-rs/waterui/commit/d8255fe6c623cdc669e2bf1e07fa456e9cdf58ee"
        },
        "date": 1788781122626,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 175627,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 137917,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 19889,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 15617,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "686eef60ba2359c4399f5aaf4c7bf76638b321bc",
          "message": "Merge pull request #445 from water-rs/agent/dependency-bumps-405\n\nbuild(deps): take the outstanding independent dependency releases",
          "timestamp": "2026-09-08T09:44:33Z",
          "url": "https://github.com/water-rs/waterui/commit/686eef60ba2359c4399f5aaf4c7bf76638b321bc"
        },
        "date": 1788865115857,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 144631,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 110720,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 19239,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 15115,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b37d3b835624d9087a379020d96022afa3dca9bd",
          "message": "Merge pull request #445 from water-rs/agent/dependency-bumps-405\n\nbuild(deps): take the outstanding independent dependency releases",
          "timestamp": "2026-09-08T09:44:33Z",
          "url": "https://github.com/water-rs/waterui/commit/b37d3b835624d9087a379020d96022afa3dca9bd"
        },
        "date": 1788951729534,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 69845,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 61017,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 11058,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 10150,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4abe06f084ea363d4b7969802bbb83ecf9a8b643",
          "message": "Merge pull request #527 from water-rs/agent/ffi-header-job-526\n\nci(ffi): build the header generator outside the framework graph and cache its expansion",
          "timestamp": "2026-09-10T06:05:37Z",
          "url": "https://github.com/water-rs/waterui/commit/4abe06f084ea363d4b7969802bbb83ecf9a8b643"
        },
        "date": 1789037817032,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 155037,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 116094,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 27076,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 19663,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8478096f9eba3745cc0bca6e476ff7714dede57a",
          "message": "ci(release): give the CLI binary legs the tools they build with (#541)\n\n* ci(release): give the CLI binary legs the tools they build with\n\nThe `waterui-cli-v0.2.0` release built one binary out of eight, so\n`Upload Release Assets` was skipped and the release carries no download.\nThree separate pre-existing gaps in this workflow, one per platform:\n\n* Linux legs never install the workspace's native libraries, so\n  `cros-libva`'s build script stops with \"libva is not found\"; the\n  aarch64 leg failed a second way, cross-compiling from x86_64 with a\n  pkg-config that has no cross configuration. Both legs now run the same\n  `setup-linux-deps` every other Linux job runs, and aarch64 builds\n  natively on `ubuntu-24.04-arm` instead of cross-compiling.\n* Windows images ship no `dxc`, so `filtrate`'s shader compilation fails\n  with \"unable to execute dxc: program not found\" on both Windows legs.\n  Install it the way `windows.yml` and `bench.yml` already do.\n* `refresh-apt-index` names 24.04's deb822 `ubuntu.sources`\n  unconditionally. The WPE runtime legs run on 22.04, where that file\n  does not exist: apt then resolves an empty index, reports every\n  package as unlocatable, and `setup-linux-deps` aborts. Pick the file\n  the runner actually has, and fail loudly when it has neither.\n\nFixes #540\n\n* build(kit): take the half-precision decode fix that unblocks Intel macOS\n\nThe `x86_64-apple-darwin` leg of the CLI release failed in the codec\nkit's Swift sources: `Float16` is unavailable when targeting x86_64\nmacOS, so the same file that compiles on Apple silicon does not compile\nfor Intel. water-rs/waterkit#52 widens those pixels arithmetically and\nis merged; this moves the submodule onto it.",
          "timestamp": "2026-09-11T10:48:18Z",
          "url": "https://github.com/water-rs/waterui/commit/8478096f9eba3745cc0bca6e476ff7714dede57a"
        },
        "date": 1789124068348,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 159584,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 117966,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 21570,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 17082,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ff78fa8ee28aa297d5c280c61dda23e62ba8e0eb",
          "message": "Merge pull request #581 from water-rs/chore/backend-pins-579\n\nbuild(backends): pin the merged backend dev heads",
          "timestamp": "2026-09-12T07:35:37Z",
          "url": "https://github.com/water-rs/waterui/commit/ff78fa8ee28aa297d5c280c61dda23e62ba8e0eb"
        },
        "date": 1789209023718,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 160741,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 112139,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 23163,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16322,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c0dbd3d1bcb7a9aac8f2c1591621c5cbccbacfbd",
          "message": "feat(a11y): add the Dialog accessibility role (#653)\n\n* feat(a11y): add the Dialog accessibility role\n\nModal surfaces need distinct semantics from a plain group. Adds the\nrole to the shared enum, FFI code 29, the GTK/accesskit mappings, and\nthe Apple/Android decode tables.\n\n* chore: deduplicate darling in the lockfile\n\n* feat(backend-core)!: add a shadow primitive to DrawContext\n\nElevated chrome (menus, dialogs, picker popups) could not cast shadows:\nthe trait only fills and strokes. Adds draw_shadow so a theme can cast a\nblurred shadow that follows the surface's corner radii. Implementors\ngain a required method — hydrolysis and the theme test doubles provide\ntheirs in their own repositories.\n\n* build: pin the backend implementations carrying draw_shadow",
          "timestamp": "2026-09-13T11:16:46Z",
          "url": "https://github.com/water-rs/waterui/commit/c0dbd3d1bcb7a9aac8f2c1591621c5cbccbacfbd"
        },
        "date": 1789299763903,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 155258,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 106562,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 24957,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 16377,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "51524e240644547bec3059e2e0c5132a22f34262",
          "message": "Merge pull request #853 from water-rs/feat/run-env-flag\n\nfeat(cli): forward --env KEY=VALUE to the launched app",
          "timestamp": "2026-09-14T10:44:05Z",
          "url": "https://github.com/water-rs/waterui/commit/51524e240644547bec3059e2e0c5132a22f34262"
        },
        "date": 1789386141579,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 132444,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 101762,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 20408,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14083,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1797834806721,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 174419,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 122247,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 9097,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 6768,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1797920582099,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 291987,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 190496,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 15532,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 10537,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798006798524,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 265788,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 177896,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 14171,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 9134,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798093925402,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 266540,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 176294,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 16462,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 9769,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798180198873,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 298987,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 187883,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 20133,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 12317,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798266450854,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 355238,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 252826,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 18703,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 11403,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798352065108,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 223144,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 157441,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22964,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14515,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798438734556,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 175471,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 126385,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 11865,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 8729,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798526412106,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 299764,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 213001,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 18500,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 11441,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "811ee23ba550aa4cc95828c162c5f8e1b4cbf4b5",
          "message": "Merge pull request #6087 from water-rs/fix/macos-metal-resume\n\nPace macOS Metal surfaces from their window display link",
          "timestamp": "2026-12-30T06:20:55Z",
          "url": "https://github.com/water-rs/waterui/commit/811ee23ba550aa4cc95828c162c5f8e1b4cbf4b5"
        },
        "date": 1798612691547,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 262569,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 173899,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 22484,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 14015,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3306859c7824490e78a8553237e63c84a00da831",
          "message": "Merge pull request #6094 from water-rs/perf/display-pulse\n\nDeliver animation frames to active, visible views",
          "timestamp": "2026-12-30T20:40:56Z",
          "url": "https://github.com/water-rs/waterui/commit/3306859c7824490e78a8553237e63c84a00da831"
        },
        "date": 1798699074383,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 331277,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 202315,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 13447,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 8947,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "326a1cbe4c166dd5d4a3faa7ec5b956ee38fb1e0",
          "message": "Merge pull request #6096 from water-rs/perf/shared-metal-uploads\n\nperf(graphics): use direct frame uploads on shared integrated Metal devices",
          "timestamp": "2027-01-01T01:23:44Z",
          "url": "https://github.com/water-rs/waterui/commit/326a1cbe4c166dd5d4a3faa7ec5b956ee38fb1e0"
        },
        "date": 1798785181965,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 360841,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 208162,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 21055,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 12192,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a2f56d3d694c3ee7bfd0741afb3091d7c1d7222b",
          "message": "Merge pull request #6098 from water-rs/perf/clipped-leaf-rollback\n\nAvoid copying earlier draw ranges for every clipped leaf",
          "timestamp": "2027-01-01T10:23:47Z",
          "url": "https://github.com/water-rs/waterui/commit/a2f56d3d694c3ee7bfd0741afb3091d7c1d7222b"
        },
        "date": 1798871542687,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 372489,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 232927,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 17930,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 12622,
            "unit": "us"
          }
        ]
      }
    ],
    "WaterUI Bench (windows-latest)": [
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "f63a8849bf2789abc192ca3124f806de0172f5b4",
          "message": "chore(ffi): regenerate the C header after the doc-comment cleanup\n\ncbindgen carries Rust doc comments straight into `waterui.h`, so\nbackticking the generics in them — done so rustdoc would stop reading\n`Metadata<Environment>` as an unclosed HTML tag — changed the generated\nheader too. All three copies move together, and the pins follow.\n\nThe header check is what caught this, which is exactly its job: the\nrustdoc cleanup edited five files under `ffi/` and I did not regenerate.",
          "timestamp": "2026-08-24T07:17:34Z",
          "url": "https://github.com/water-rs/waterui/commit/f63a8849bf2789abc192ca3124f806de0172f5b4"
        },
        "date": 1787557317966,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7839174,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6763646,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 111696,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 54865,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "611d807a69a841dfe6dd7aab650deb1aa669f666",
          "message": "fix(hydrolysis): reclaim GPU memory after the renderer is gone, not before\n\nThe previous attempt put the reclaim in `OffscreenSurface`'s own drop, where\nit cannot do its job: `RuntimeWindow` declares its platform window before its\nrenderer, fields drop in declaration order, so the surface goes first and the\npoll runs while Vello still holds every pipeline and buffer it allocated.\nWindows kept running out of memory in the perf probe, which builds and drops\n278 runtimes on one device.\n\n`OffscreenGpuContext::reclaim` is now explicit, and `HeadlessRuntime` holds a\nguard declared after everything that owns GPU resources — the same reason\n`_executor_teardown` sits where it does — so the device is asked to release a\nruntime's allocations once that runtime is entirely gone. `TestHost::render`\ndrops its renderer and window and reclaims before returning, so a host that\nrenders repeatedly does not accumulate either.\n\nThe surface keeps its own reclaim for a bare surface with no renderer above\nit; that is all it can see from there.\n\nWindows was down to this one test: 1683 passed, 1 failed. Locally 41 tests\npass and the probe reports the same ratios in 22s.",
          "timestamp": "2026-08-25T04:39:57Z",
          "url": "https://github.com/water-rs/waterui/commit/611d807a69a841dfe6dd7aab650deb1aa669f666"
        },
        "date": 1787642684810,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7852057,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6967028,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 86124,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 50033,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "cca2121dd858429296cbac21a77c9ea5b9d023b8",
          "message": "ci: cap how many wgpu devices Windows creates at once\n\n`selected_tooltip_exposes_accessibility_labels` failed in `request_device`\nwith `Core(Device(OutOfMemory))`, exhausting all three retries, and its\nneighbours in the same file were reported flaky in the same run — passing\nonly on a retry. Tests that fail when run beside others and pass when run\nagain are not broken tests; they are tests at a resource limit.\n\nThe resource is wgpu devices. Nearly every test package mounts a\n`waterui-testing` host and each host requests its own device, so nextest's\ndefault of one test per core means four live devices. `windows-latest` has\nno GPU, so all four are WARP devices sharing the machine's 16 GB, and the\nsuite ran out.\n\nCapped at two on Windows through a test group, which is the only way to\nexpress this per-platform — `test-threads` is profile-wide. Every test still\nruns; the peak number of live WARP devices halves. Confirmed inert\nelsewhere: `nextest show-config test-groups` reports \"(no matches)\" on\nmacOS, and the Linux runners rasterize on llvmpipe, which is far cheaper per\ndevice.\n\nThis lengthens the Windows job. That is the cost of a runner with no GPU,\nand it buys a result that means something.",
          "timestamp": "2026-08-25T17:41:55Z",
          "url": "https://github.com/water-rs/waterui/commit/cca2121dd858429296cbac21a77c9ea5b9d023b8"
        },
        "date": 1787729084873,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 8224312,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 7086002,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 66695,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 46768,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "cf9ad72aac303f6a7eab0ea0b8c695e93184f16d",
          "message": "chore: record the WaterKit licence texts",
          "timestamp": "2026-08-27T18:03:01Z",
          "url": "https://github.com/water-rs/waterui/commit/cf9ad72aac303f6a7eab0ea0b8c695e93184f16d"
        },
        "date": 1787853879043,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 8144387,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 7415344,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 55654,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 41346,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "57535ef91f8aa0d740ea67420e967c3f0566b3f4",
          "message": "fix(browser-cef): document the Windows sandbox unsafe blocks\n\nThe Windows-only cfg block was never compiled by the macOS lint passes,\nso these three calls escaped the CEF C-ABI safety-comment cleanup; the\nWindows workspace clippy leg now compiles browser-cef through the C1\nexample dependencies and rejects them.\n\nClaude-Session: https://claude.ai/code/session_01XwLTWGKnqhKDu4ym3qEobm",
          "timestamp": "2026-08-28T12:03:47Z",
          "url": "https://github.com/water-rs/waterui/commit/57535ef91f8aa0d740ea67420e967c3f0566b3f4"
        },
        "date": 1787943110798,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7260301,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6635450,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 57684,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 43127,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788008299521,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7703622,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6492823,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 70698,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 51532,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788088416216,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 8007529,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6845109,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 295073,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 127551,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788178979389,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7019841,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6285969,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 70224,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 48580,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "id": "bf9545ce3621a1248944b209e137b26757dde472",
          "message": "docs: require GitHub issues and PRs targeting dev\n\nAgents must file each finding as a self-contained GitHub issue and land\nthe fix as a pull request against `dev`. Direct pushes to `dev` and\n`main` are no longer allowed. Issues must not be phased or sequenced\nslices of a larger plan.",
          "timestamp": "2026-08-29T04:01:35Z",
          "url": "https://github.com/water-rs/waterui/commit/bf9545ce3621a1248944b209e137b26757dde472"
        },
        "date": 1788260335204,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7793728,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6680672,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 61039,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 43412,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ce31ee685c242b052555d89dd8b064c40f3eba95",
          "message": "Merge pull request #242 from water-rs/agent/hydrolysis-scene-engine-per-adapter-v2\n\nfix(hydrolysis): keep materialized views out of the address-keyed measure cache",
          "timestamp": "2026-09-02T09:22:39Z",
          "url": "https://github.com/water-rs/waterui/commit/ce31ee685c242b052555d89dd8b064c40f3eba95"
        },
        "date": 1788348304821,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 6829201,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6009994,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 81730,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 50399,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4623c37038814dbc2d2314061a32b7a968b8980d",
          "message": "Merge pull request #293 from water-rs/agent/kit-pin-waterkit-dev\n\nbuild(kit): pin waterkit at dev, where the tracked-and-ignored Info.plist is fixed",
          "timestamp": "2026-09-03T09:58:00Z",
          "url": "https://github.com/water-rs/waterui/commit/4623c37038814dbc2d2314061a32b7a968b8980d"
        },
        "date": 1788434078153,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7804475,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6781614,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 69671,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 46436,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d85894817a4806b6e39ef9876d3510fdfb336d80",
          "message": "Merge pull request #317 from water-rs/agent/ci-audit-prebuilt\n\nci: install cargo-audit prebuilt instead of compiling it on every run",
          "timestamp": "2026-09-04T00:05:38Z",
          "url": "https://github.com/water-rs/waterui/commit/d85894817a4806b6e39ef9876d3510fdfb336d80"
        },
        "date": 1788520257578,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 9344672,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 7968008,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 65425,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 41102,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c7e196ae65e78256003e1666018b575ce94ff972",
          "message": "Merge pull request #346 from water-rs/agent/failure-report-diagnostics\n\nfix(cli): report the diagnostics a failed command's tail elides",
          "timestamp": "2026-09-05T08:49:35Z",
          "url": "https://github.com/water-rs/waterui/commit/c7e196ae65e78256003e1666018b575ce94ff972"
        },
        "date": 1788604804686,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 8744466,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6936620,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 52440,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35976,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "5efdd361dc48c2a808b008a52d2e9cf580ce7202",
          "message": "Merge pull request #364 from water-rs/agent/hybrid-image-brush-319\n\nci(coverage): install the Vulkan software driver the GPU tests need",
          "timestamp": "2026-09-06T07:37:59Z",
          "url": "https://github.com/water-rs/waterui/commit/5efdd361dc48c2a808b008a52d2e9cf580ce7202"
        },
        "date": 1788690638292,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 419375,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 371071,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 59209,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 42008,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "d8255fe6c623cdc669e2bf1e07fa456e9cdf58ee",
          "message": "Merge pull request #400 from water-rs/agent/dep-check-submodules-195\n\nfix(ci): check out submodules in the dependency check and fail on tooling errors",
          "timestamp": "2026-09-07T10:11:08Z",
          "url": "https://github.com/water-rs/waterui/commit/d8255fe6c623cdc669e2bf1e07fa456e9cdf58ee"
        },
        "date": 1788781125840,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 444016,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 400655,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 65871,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 46710,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "686eef60ba2359c4399f5aaf4c7bf76638b321bc",
          "message": "Merge pull request #445 from water-rs/agent/dependency-bumps-405\n\nbuild(deps): take the outstanding independent dependency releases",
          "timestamp": "2026-09-08T09:44:33Z",
          "url": "https://github.com/water-rs/waterui/commit/686eef60ba2359c4399f5aaf4c7bf76638b321bc"
        },
        "date": 1788865118196,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 462004,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 405549,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 91856,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 56700,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "b37d3b835624d9087a379020d96022afa3dca9bd",
          "message": "Merge pull request #445 from water-rs/agent/dependency-bumps-405\n\nbuild(deps): take the outstanding independent dependency releases",
          "timestamp": "2026-09-08T09:44:33Z",
          "url": "https://github.com/water-rs/waterui/commit/b37d3b835624d9087a379020d96022afa3dca9bd"
        },
        "date": 1788951732371,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 446893,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 392223,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 60112,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 46109,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "4abe06f084ea363d4b7969802bbb83ecf9a8b643",
          "message": "Merge pull request #527 from water-rs/agent/ffi-header-job-526\n\nci(ffi): build the header generator outside the framework graph and cache its expansion",
          "timestamp": "2026-09-10T06:05:37Z",
          "url": "https://github.com/water-rs/waterui/commit/4abe06f084ea363d4b7969802bbb83ecf9a8b643"
        },
        "date": 1789037820690,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 428579,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 386713,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 60064,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 45576,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "8478096f9eba3745cc0bca6e476ff7714dede57a",
          "message": "ci(release): give the CLI binary legs the tools they build with (#541)\n\n* ci(release): give the CLI binary legs the tools they build with\n\nThe `waterui-cli-v0.2.0` release built one binary out of eight, so\n`Upload Release Assets` was skipped and the release carries no download.\nThree separate pre-existing gaps in this workflow, one per platform:\n\n* Linux legs never install the workspace's native libraries, so\n  `cros-libva`'s build script stops with \"libva is not found\"; the\n  aarch64 leg failed a second way, cross-compiling from x86_64 with a\n  pkg-config that has no cross configuration. Both legs now run the same\n  `setup-linux-deps` every other Linux job runs, and aarch64 builds\n  natively on `ubuntu-24.04-arm` instead of cross-compiling.\n* Windows images ship no `dxc`, so `filtrate`'s shader compilation fails\n  with \"unable to execute dxc: program not found\" on both Windows legs.\n  Install it the way `windows.yml` and `bench.yml` already do.\n* `refresh-apt-index` names 24.04's deb822 `ubuntu.sources`\n  unconditionally. The WPE runtime legs run on 22.04, where that file\n  does not exist: apt then resolves an empty index, reports every\n  package as unlocatable, and `setup-linux-deps` aborts. Pick the file\n  the runner actually has, and fail loudly when it has neither.\n\nFixes #540\n\n* build(kit): take the half-precision decode fix that unblocks Intel macOS\n\nThe `x86_64-apple-darwin` leg of the CLI release failed in the codec\nkit's Swift sources: `Float16` is unavailable when targeting x86_64\nmacOS, so the same file that compiles on Apple silicon does not compile\nfor Intel. water-rs/waterkit#52 widens those pixels arithmetically and\nis merged; this moves the submodule onto it.",
          "timestamp": "2026-09-11T10:48:18Z",
          "url": "https://github.com/water-rs/waterui/commit/8478096f9eba3745cc0bca6e476ff7714dede57a"
        },
        "date": 1789124071031,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 431891,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 387517,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 59063,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 44231,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "ff78fa8ee28aa297d5c280c61dda23e62ba8e0eb",
          "message": "Merge pull request #581 from water-rs/chore/backend-pins-579\n\nbuild(backends): pin the merged backend dev heads",
          "timestamp": "2026-09-12T07:35:37Z",
          "url": "https://github.com/water-rs/waterui/commit/ff78fa8ee28aa297d5c280c61dda23e62ba8e0eb"
        },
        "date": 1789209026756,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 423992,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 377260,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 62188,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 42291,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "c0dbd3d1bcb7a9aac8f2c1591621c5cbccbacfbd",
          "message": "feat(a11y): add the Dialog accessibility role (#653)\n\n* feat(a11y): add the Dialog accessibility role\n\nModal surfaces need distinct semantics from a plain group. Adds the\nrole to the shared enum, FFI code 29, the GTK/accesskit mappings, and\nthe Apple/Android decode tables.\n\n* chore: deduplicate darling in the lockfile\n\n* feat(backend-core)!: add a shadow primitive to DrawContext\n\nElevated chrome (menus, dialogs, picker popups) could not cast shadows:\nthe trait only fills and strokes. Adds draw_shadow so a theme can cast a\nblurred shadow that follows the surface's corner radii. Implementors\ngain a required method — hydrolysis and the theme test doubles provide\ntheirs in their own repositories.\n\n* build: pin the backend implementations carrying draw_shadow",
          "timestamp": "2026-09-13T11:16:46Z",
          "url": "https://github.com/water-rs/waterui/commit/c0dbd3d1bcb7a9aac8f2c1591621c5cbccbacfbd"
        },
        "date": 1789299766642,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 438015,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 352269,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 57074,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 35730,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "51524e240644547bec3059e2e0c5132a22f34262",
          "message": "Merge pull request #853 from water-rs/feat/run-env-flag\n\nfeat(cli): forward --env KEY=VALUE to the launched app",
          "timestamp": "2026-09-14T10:44:05Z",
          "url": "https://github.com/water-rs/waterui/commit/51524e240644547bec3059e2e0c5132a22f34262"
        },
        "date": 1789386144659,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 439506,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 378529,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 59939,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 39005,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1797834810906,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 16096387,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15769376,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 169119,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 150357,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1797920586575,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 16553286,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 16003915,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 86802,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 68495,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798006802033,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7476613,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 7340698,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 114675,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 107342,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798093930602,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 15177400,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15069559,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 174064,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 150798,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798180203056,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 16556995,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 16151895,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 98319,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 75984,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798266455112,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 15968640,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15851850,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 99979,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 73327,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798352070113,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 6203050,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 6159508,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 112321,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 97250,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798438737435,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 5979561,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 5940012,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 106367,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 99467,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "e7feda4bec7954db501c347f86611610cab7d0df",
          "message": "Merge pull request #6080 from water-rs/deps/405-macro-inputs\n\nbuild(deps): share syn 3 and update erased-serde and uuid",
          "timestamp": "2026-12-21T05:23:23Z",
          "url": "https://github.com/water-rs/waterui/commit/e7feda4bec7954db501c347f86611610cab7d0df"
        },
        "date": 1798526416592,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 15175877,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15075014,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 171780,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 150195,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "811ee23ba550aa4cc95828c162c5f8e1b4cbf4b5",
          "message": "Merge pull request #6087 from water-rs/fix/macos-metal-resume\n\nPace macOS Metal surfaces from their window display link",
          "timestamp": "2026-12-30T06:20:55Z",
          "url": "https://github.com/water-rs/waterui/commit/811ee23ba550aa4cc95828c162c5f8e1b4cbf4b5"
        },
        "date": 1798612695374,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 15534115,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15376000,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 168916,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 150239,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "3306859c7824490e78a8553237e63c84a00da831",
          "message": "Merge pull request #6094 from water-rs/perf/display-pulse\n\nDeliver animation frames to active, visible views",
          "timestamp": "2026-12-30T20:40:56Z",
          "url": "https://github.com/water-rs/waterui/commit/3306859c7824490e78a8553237e63c84a00da831"
        },
        "date": 1798699078624,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 15412389,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15284618,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 174816,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 146030,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "326a1cbe4c166dd5d4a3faa7ec5b956ee38fb1e0",
          "message": "Merge pull request #6096 from water-rs/perf/shared-metal-uploads\n\nperf(graphics): use direct frame uploads on shared integrated Metal devices",
          "timestamp": "2027-01-01T01:23:44Z",
          "url": "https://github.com/water-rs/waterui/commit/326a1cbe4c166dd5d4a3faa7ec5b956ee38fb1e0"
        },
        "date": 1798785186285,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 16424074,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 15882463,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 91982,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 73579,
            "unit": "us"
          }
        ]
      },
      {
        "commit": {
          "author": {
            "name": "Lexo Liu",
            "username": "lexoliu",
            "email": "me@lexo.cool"
          },
          "committer": {
            "name": "GitHub",
            "username": "web-flow",
            "email": "noreply@github.com"
          },
          "id": "a2f56d3d694c3ee7bfd0741afb3091d7c1d7222b",
          "message": "Merge pull request #6098 from water-rs/perf/clipped-leaf-rollback\n\nAvoid copying earlier draw ranges for every clipped leaf",
          "timestamp": "2027-01-01T10:23:47Z",
          "url": "https://github.com/water-rs/waterui/commit/a2f56d3d694c3ee7bfd0741afb3091d7c1d7222b"
        },
        "date": 1798871546543,
        "tool": "customSmallerIsBetter",
        "benches": [
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame p95",
            "value": 7976344,
            "unit": "us"
          },
          {
            "name": "stress-example/stress_steady_redraw/steady-redraw frame mean",
            "value": 7863587,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame p95",
            "value": 75044,
            "unit": "us"
          },
          {
            "name": "list-example/list_wheel_scroll/wheel-scroll frame mean",
            "value": 66033,
            "unit": "us"
          }
        ]
      }
    ]
  }
}