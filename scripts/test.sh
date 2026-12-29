#!/usr/bin/env bash
# Module- and feature-scoped test runner for Verve (zero external dependencies).
#
# Usage:
#   scripts/test.sh list
#   scripts/test.sh <module> [feature] [--dry-run] [-- <extra cargo test args>]
#   scripts/test.sh changed [base] [--dry-run] [-- <extra cargo test args>]
#
# Examples:
#   scripts/test.sh browser window
#   scripts/test.sh browser components
#   scripts/test.sh net http1
#   scripts/test.sh boa jit-t2:arith -- --nocapture
#   scripts/test.sh changed main --dry-run
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

DRY_RUN=0
EXTRA_ARGS=()
STEPS_CARGO=()
STEPS_TEST=()
STEPS_ENV=()
STEPS_HARNESS=()

show_usage() {
    cat <<'EOF'
Verve scoped test runner

Usage:
  scripts/test.sh list
  scripts/test.sh <module> [feature] [--dry-run] [-- <extra cargo test args>]
  scripts/test.sh changed [base] [--dry-run] [-- <extra cargo test args>]

Use 'scripts/test.sh browser window' for headless Rune window tests.
Run 'scripts/test.sh list' to view all modules, features, and source mappings.
EOF
}

show_list() {
    cat <<'EOF'
Available modules and features:

node        Node.js core built-ins (verve crate)
            sources: crates/verve/src/{node,assert,buffer,encoding,util,intl,zlib,events,blob,path,os,process,crypto,stream,streams,fs,child_process,sqlite}*
            - core         Core Node runtime, buffer, encoding, util, intl, zlib, events, stack, symbols
            - crypto       Node & WebCrypto symmetric/asymmetric/encrypted/X.509 tests
            - stream       Node streams and WHATWG Web Streams
            - fs           Filesystem sync/async APIs and POSIX/Windows semantics
            - child        child_process spawn/exec/fork/IPC and ELECTRON_RUN_AS_NODE
            - sqlite       Native node:sqlite (DatabaseSync, StatementSync, backup)

net         HTTP/1 parser, network service pool/cache/TLS/H2, fetch and proxy
            sources: crates/verve-http1/, crates/verve-net/, crates/verve/src/{network,fetch,browser_net,sockets,transport}*
            - http1        verve-http1 HTTP/1 message parser unit tests
            - cache        verve-net HTTP cache integration tests
            - h2           verve-net HTTP/2 framing, CONTINUATION, flow control, and reconnect tests
            - fetch        Fetch API, network fetch, and browser_net host hooks
            - transport    verve-net pool/exchange/backpressure/tls + verve network & transport
            - proxy        HTTP/HTTPS/SOCKS proxy selection and routing

modules     CJS/ESM loaders, TypeScript strip/transform, code cache, and npm installer
            sources: crates/verve/src/{modules,cjs_exports,esm*,import_map,module_hooks,package_json,typescript,code_cache*,npm}*
            - cjs          CommonJS require, module hooks, and host module sources
            - esm          ECMAScript modules, TLA, cycles, and CJS interop
            - ts           TypeScript stripping and transform (oxc)
            - code-cache   Bytecode cache serialization, packs, permissions, and sweep
            - npm          Built-in npm dependency resolver and tarball installer

isolation   Worlds, Web/Node workers, node:vm, isolates, and embedder hooks
            sources: crates/verve/src/{world,worker*,vm,isolate,embed,hooks,clone,alloc_tag,external_bytes}*
            - worlds       Isolated JS worlds and world module loading rules
            - workers      Worker threads, confinement, and host-sourced worker scripts
            - vm           node:vm contexts and script execution
            - embedder     Isolate lifecycle, embedder hooks, and cross-isolate MessagePorts

web         Web platform primitives in verve crate (events, messaging, origin, IndexedDB)
            sources: crates/verve/src/{dom_events,messaging,origin,indexeddb,web,navigator}*
            - events       DOM Event / EventTarget / CustomEvent semantics
            - messaging    MessageChannel / MessagePort / structured clone
            - origin       WHATWG Origin parsing and comparisons
            - idb          IndexedDB transactions, indices, and persistence

cli         Verve CLI runner, permission model, JS profiler, WebAssembly, and JIT integration
            sources: crates/verve/src/bin/verve.rs, crates/verve/src/{cli*,permission,js_profile,wasm}.rs, crates/verve/tests/jit.rs
            - cli          CLI flags, profiler output, and Rebon acceptance harness
            - permission   Runtime permission flags and confinement checks
            - wasm         WebAssembly (wasmi) runtime integration
            - jit          Verve JIT integration tests (--features jit)

napi        Node-API (N-API v10) native addon runtime and CLI loading
            sources: crates/verve-napi/, crates/verve/build.rs, crates/verve/src/addon.rs, crates/verve/tests/napi*.rs
            - p0           N-API P0 core addon tests
            - p1           N-API P1 addon tests
            - p2           N-API P2 addon tests
            - p3           N-API P3 addon tests
            - conformance  verve-napi unit + addon conformance suite
            - cli          Root verve CLI .node loading and N-API ecosystem gaps

asar        Electron ASAR archive reader/writer (verve-asar)
            sources: crates/verve-asar/
            features: (default crate test suite)

dom         DOM tree, CSS cascade, page loader, editing, media, and Web APIs (verve-dom)
            sources: crates/verve-dom/
            - core         DOM arena, basics, collections, shadow, custom elements, observers, XML
            - css          CSS cascade, values, variables, layers, logical, pseudo, animations, restyle oracle
            - css-matrix   Modern CSS capability matrix & regression probes (css::matrix)
            - load         HTML/script loader, frames, realms, worlds, React/turndown/dsh integration
            - editing      contenteditable, editors, input, IME, selection, clipboard, drag, forms
            - media        Canvas 2D, media playback hooks, and MSE
            - web          DOM fetch, XHR, CORS, cookies, origin, permissions, transport, messaging

layout      Box layout engine, incremental layout, CSS feature matrix, and behavior (verve-layout)
            sources: crates/verve-layout/, crates/taffy/
            - taffy        Local CSS layout algorithm unit tests
            - flow         Core unit tests, geometry, inline, logical, markers, pseudo boxes, text, controls
            - incremental  Incremental layout, subtree, images, lists, and pseudo updates
            - css-matrix   CSS feature matrix integration suite
            - behavior     Layout behavior and Chromium oracle checks

electron    Headless Electron runtime, IPC, preload, net/protocol, system APIs, and fixtures
            sources: crates/verve-electron/, tests/electron/
            - app          app, BrowserWindow, webContents, lifecycle, shell contract, and core bindings
            - ipc          ipcMain/ipcRenderer, frames, iframes, page loads, and workers
            - preload      preload, contextBridge, realm modules, and isolate/script code cache
            - net          net.request, custom protocols, sessions/cookies, and webRequest schemes
            - system       system_a, menu, devtools, inspector, profiler, forms, geometry, input
            - fixtures     Headless Electron fixture app suite (tests/electron/apps)

gpui        GPUI shell & headless-safe rendering tests (auto-sets VERVE_NO_SYSTEM_DIALOGS=1)
            sources: crates/verve-gpui/
            - shell        Headless GPUI shell, keymap, CLI binary, and welcome-drop tests
            - render       GPUI rendering, boxes, forms, images, lists, masks, and text tests
            - window       Real-window, menu/tray, inspector, frame pacing, and idle-CPU tests

gpu         Offscreen wgpu WebGPU/WebGL engine, surface lifecycle, and GLSL->WGSL (verve-gpu)
            sources: crates/verve-gpu/
            - parse        WebGPU string enum parsing and format round-trips
            - surface      OffscreenSurface sizing, configure/resize lifecycle, and readback checks
            - webgpu       WebGpuEngine handles, buffer mapping, encoder/pass validation, and error scopes
            - webgl        WebGlContext state machine, error queue, FBO/buffer/texture/program validation
            - glsl         GLSL ES 1.00/3.00 -> WGSL translator and preprocessor errors

page        Shared page engine: PageLayout, PageImages, MediaFetchBroker, input dispatch (verve-page)
            sources: crates/verve-page/
            - layout       PageLayout incremental updates, box queries, scroll glides, and hibernate/restore
            - images       PageImages async decode pool, SVG/canvas sync, budgets, and purge_hidden
            - media        MediaFetchBroker 206 range streaming, chunk cache, MSE, and mock media
            - input        dispatch_person_input keys, IME, pointer/contextmenu, and form controls

webview     GPUI webview component: DomView, AppRegion, keymap, frame_stats, screenshot (verve-webview)
            sources: crates/verve-webview/
            - dom          DomView, DomElement, AppRegion drag areas, and FrameStats
            - input        keymap, keyboard/pointer/wheel/IME input, echo, controls, popup, picker, drop
            - screenshot   Offscreen tiny-skia screenshot rasterizer, pictures, masks, and effects
            - plan         DisplayList viewport planning, text measurer, font names, and bench helpers

browser     Standalone multi-tab zero-trust browser shell (verve-browser)
            sources: crates/verve-browser/, crates/verve-browser-components/, crates/verve-setup/
            - window       Rune headless window scripts, screenshots, and frontend unit tests
            - components   Browser layout, GPUI, Electron feature on/off, and headless Rune
            - setup        Verve Browser native installer unit & E2E tests (verve-setup)
            - tabs         Multi-tab lifecycle, switching/closing, background discard policy, and history
            - policy       Address bar URL normalization, disallowed scheme blocking, cookies, proxy, sandbox
            - guest        WebPageGuest isolate lifecycle, media integration, FOUC, and code cache
            - gpu-smoke    Browser WebGL/WebGPU offscreen GPU smoke integration tests

boa         Boa JS engine & JIT v2 workspace (--manifest-path crates/boa/Cargo.toml)
            sources: crates/boa/
            - heap         boa_heap Immix GC and cell runtime
            - mir          boa_mir SSA IR, verifier, passes, and Cranelift lowering
            - masm         boa_masm macro-assembler and executable memory
            - regex        boa_regex bytecode compiler and backtracking VM
            - jit-t1       boa_jit T1 baseline JIT tests (tests::j6_baseline)
            - jit-t2       boa_jit T2 optimizing JIT tests (tests::j7_opt::, or jit-t2:<arith|collections|deopt|diff|gc|ic|inline|osr|strings>)
            - builtins     boa_builtins standalone crate unit tests
            - engine       boa_core library tests and boa_engine integration tests (including core_suite)

jit         Dedicated JIT v2 verification: T1/T2 suites, differential checks, stress matrix, and jit+fuzz
            sources: crates/boa/core/{jit,core/src/vm/jit.rs,jit_abi,mir,masm}/, crates/verve/tests/jit.rs
            - t1           boa_jit T1 baseline JIT tests (tests::j6_baseline)
            - t2           boa_jit T2 optimizing JIT tests (tests::j7_opt)
            - diff         Deterministic multi-seed T0 == T1 == T2 differential suite (j7_opt::diff)
            - stress       T2 stress matrix: DEOPT_STRESS=first, GC_MOVE_ALL+HEAP_VERIFY, INVALIDATE_STRESS
            - fuzz-check   Verify boa_jit --features fuzz compiles and runs JIT with unlimited budget
            - verve        Root verve --features jit --test jit integration suite
EOF
}

add_step() {
    local cargo_args="$1"
    local test_args="${2:-}"
    local env_prefix="${3:-}"
    local has_harness="${4:-1}"
    STEPS_CARGO+=("$cargo_args")
    STEPS_TEST+=("$test_args")
    STEPS_ENV+=("$env_prefix")
    STEPS_HARNESS+=("$has_harness")
}

is_j7_submod() {
    case "$1" in
        arith|collections|deopt|diff|gc|ic|inline|osr|strings) return 0 ;;
        *) return 1 ;;
    esac
}

queue_feature() {
    local mod="$1"
    local feat="$2"
    case "$mod:$feat" in
        node:core)
            add_step "-p verve --lib buffer"
            add_step "-p verve --lib encoding"
            add_step "-p verve --lib intl"
            add_step "-p verve --lib path"
            add_step "-p verve --lib querystring"
            add_step "-p verve --lib zlib"
            add_step "-p verve --test core"
            ;;
        node:crypto)
            add_step "-p verve --lib crypto"
            add_step "-p verve --test node_io" "crypto:: crypto_asymmetric:: crypto_encrypted:: crypto_x509::"
            ;;
        node:stream)
            add_step "-p verve --lib stream"
            add_step "-p verve --test node_io" "stream:: streams:: stream_web::"
            ;;
        node:fs)
            add_step "-p verve --lib fs"
            add_step "-p verve --test fs"
            ;;
        node:child)
            add_step "-p verve --lib child_process"
            add_step "-p verve --test node_io child_process::"
            add_step "-p verve --test run_as_node" "" "" 0
            ;;
        node:sqlite)
            add_step "-p verve --lib sqlite::"
            ;;
        net:http1)
            add_step "-p verve-http1"
            ;;
        net:cache)
            add_step "-p verve-net --test cache"
            ;;
        net:h2)
            add_step "-p verve-net --test http2"
            ;;
        net:fetch)
            add_step "-p verve --lib fetch"
            add_step "-p verve --test net" "fetch:: fetch_network:: browser_net::"
            ;;
        net:transport)
            add_step "-p verve-net --lib --test pool --test exchange --test backpressure --test tls"
            add_step "-p verve --test net" "network:: transport::"
            ;;
        net:proxy)
            add_step "-p verve --lib network::proxy"
            add_step "-p verve --test net proxy::"
            ;;
        modules:cjs)
            add_step "-p verve --test modules_cli" "modules:: module_hooks:: module_source::"
            ;;
        modules:esm)
            add_step "-p verve --test modules_cli esm::"
            ;;
        modules:ts)
            add_step "-p verve --test modules_cli typescript::"
            ;;
        modules:code-cache)
            add_step "-p verve --lib code_cache" "--test-threads=1"
            add_step "-p verve --test modules_cli code_cache::"
            ;;
        modules:npm)
            add_step "-p verve --lib npm"
            add_step "-p verve --test modules_cli npm::"
            ;;
        isolation:worlds)
            add_step "-p verve --test isolation" "worlds:: world_modules::"
            ;;
        isolation:workers)
            add_step "-p verve --test isolation" "worker:: worker_confinement:: worker_source::"
            ;;
        isolation:vm)
            add_step "-p verve --test isolation vm::"
            ;;
        isolation:embedder)
            add_step "-p verve --test isolation" "isolate:: embedder_hooks:: remote_port::"
            ;;
        web:events)
            add_step "-p verve --test web web_events::"
            ;;
        web:messaging)
            add_step "-p verve --test web web_messaging::"
            ;;
        web:origin)
            add_step "-p verve --lib origin"
            add_step "-p verve --test web origin::"
            ;;
        web:idb)
            add_step "-p verve --lib indexeddb"
            add_step "-p verve --test web indexeddb::"
            ;;
        cli:cli)
            add_step "-p verve --lib cli"
            add_step "-p verve --test modules_cli" "cli:: js_profile:: rebon::"
            ;;
        cli:permission)
            add_step "-p verve --lib permission"
            add_step "-p verve --test modules_cli permission::"
            ;;
        cli:wasm)
            add_step "-p verve --test modules_cli wasm::"
            ;;
        cli:jit)
            add_step "-p verve --features jit --test jit"
            ;;
        napi:p0)
            add_step "-p verve-napi --test addon_p0"
            ;;
        napi:p1)
            add_step "-p verve-napi --test addon_p1"
            ;;
        napi:p2)
            add_step "-p verve-napi --test addon_p2"
            ;;
        napi:p3)
            add_step "-p verve-napi --test addon_p3"
            ;;
        napi:conformance)
            add_step "-p verve-napi --lib --test addon_conformance"
            ;;
        napi:cli)
            add_step "-p verve --test napi_suite"
            ;;
        asar:)
            add_step "-p verve-asar"
            ;;
        dom:core)
            add_step "-p verve-dom --features node --lib --test dom"
            ;;
        dom:css)
            add_step "-p verve-dom --test css"
            ;;
        dom:css-matrix)
            add_step "-p verve-dom --test css matrix::"
            ;;
        dom:load)
            add_step "-p verve-dom --test loading"
            ;;
        dom:editing)
            add_step "-p verve-dom --test events"
            ;;
        dom:media)
            add_step "-p verve-dom --test canvas_media"
            ;;
        dom:web)
            add_step "-p verve-dom --test web_apis"
            ;;
        layout:taffy)
            add_step "--manifest-path crates/taffy/Cargo.toml --locked --lib"
            ;;
        layout:flow)
            add_step "-p verve-layout --lib --test flow"
            ;;
        layout:incremental)
            add_step "-p verve-layout --test incremental"
            ;;
        layout:css-matrix)
            add_step "-p verve-layout --test css_feature_matrix"
            ;;
        layout:behavior)
            add_step "-p verve-layout --test behavior"
            ;;
        electron:app)
            add_step "-p verve-electron --lib --test app"
            ;;
        electron:ipc)
            add_step "-p verve-electron --test ipc"
            ;;
        electron:preload)
            add_step "-p verve-electron --test security_asar"
            ;;
        electron:net)
            add_step "-p verve-electron --test net_session"
            ;;
        electron:system)
            add_step "-p verve-electron --test window"
            ;;
        electron:fixtures)
            add_step "-p verve-electron --test fixtures"
            ;;
        gpui:shell)
            add_step "-p verve-gpui --lib --test shell" "" "VERVE_NO_SYSTEM_DIALOGS=1"
            ;;
        gpui:render)
            add_step "-p verve-gpui --test render" "" "VERVE_NO_SYSTEM_DIALOGS=1"
            ;;
        gpui:window)
            add_step "-p verve-gpui --test window" "" "VERVE_NO_SYSTEM_DIALOGS=1"
            ;;
        gpu:parse)
            add_step "-p verve-gpu --test gpu parse::"
            ;;
        gpu:surface)
            add_step "-p verve-gpu --lib surface::"
            add_step "-p verve-gpu --test gpu surface::"
            ;;
        gpu:webgpu)
            add_step "-p verve-gpu --lib webgpu::"
            add_step "-p verve-gpu --test gpu webgpu::"
            ;;
        gpu:webgl)
            add_step "-p verve-gpu --lib webgl::"
            add_step "-p verve-gpu --test gpu webgl::"
            ;;
        gpu:glsl)
            add_step "-p verve-gpu --lib glsl::"
            add_step "-p verve-gpu --test gpu glsl::"
            ;;
        page:layout)
            add_step "-p verve-page --lib layout::"
            add_step "-p verve-page --test page layout::"
            ;;
        page:images)
            add_step "-p verve-page --lib" "images:: frames:: allocator::"
            add_step "-p verve-page --test page images::"
            ;;
        page:media)
            add_step "-p verve-page --lib media::"
            add_step "-p verve-page --test page media_broker::"
            ;;
        page:input)
            add_step "-p verve-page --test page input::"
            ;;
        webview:dom)
            add_step "-p verve-webview --lib" "dom_view:: dom_element:: app_region:: frame_stats::"
            ;;
        webview:input)
            add_step "-p verve-webview --lib" "keymap:: input:: ime:: support_tests:: hit_tests:: cursor:: wheel:: echo:: controls:: popup:: picker:: drop:: link::"
            ;;
        webview:screenshot)
            add_step "-p verve-webview --lib" "screenshot:: raster:: effects_bake:: pictures::"
            ;;
        webview:plan)
            add_step "-p verve-webview --lib" "plan:: text_measurer:: font_name:: bench::"
            ;;
        browser:components)
            add_step "-p verve-browser-components"
            add_step "-p verve-browser --lib" "components"
            add_step "-p verve-gpui --features browser-components --lib" "components" "VERVE_NO_SYSTEM_DIALOGS=1"
            add_step "-p verve-electron --features browser-components --test app" "browser_components"
            add_step "-p verve-electron --test app" "browser_components"
            add_step "-p verve-browser --no-default-features --features rune,web,devtools,renderer-process --test rune" "components::"
            ;;
        browser:window)
            add_step "-p verve-browser --no-default-features --features rune,web,devtools,renderer-process --bin verve-browser-rune --test rune --test renderer_process --test renderer_process_interaction --test renderer_failure"
            ;;
        browser:tabs)
            add_step "-p verve-browser --lib" "app:: discard:: history::"
            add_step "-p verve-browser --test browser" "tabs_lifecycle:: discard_history::"
            ;;
        browser:policy)
            add_step "-p verve-browser --lib" "url_bar:: address_bar:: cookies:: proxy::"
            add_step "-p verve-browser --test browser" "url_policy:: sandbox::"
            ;;
        browser:guest)
            add_step "-p verve-browser --lib page_guest::"
            ;;
        browser:gpu-smoke)
            add_step "-p verve-browser --test gpu_smoke"
            ;;
        browser:setup)
            add_step "-p verve-setup"
            ;;
        browser:gpu)
            add_step "-p verve-gpu --lib --test gpu"
            ;;
        browser:page)
            add_step "-p verve-page --lib --test page"
            ;;
        browser:webview)
            add_step "-p verve-webview --lib"
            ;;
        browser:browser)
            queue_module browser ""
            ;;
        boa:heap)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_heap"
            ;;
        boa:mir)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_mir"
            ;;
        boa:masm)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_masm"
            ;;
        boa:regex)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_regex"
            ;;
        boa:jit-t1)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j6_baseline::"
            ;;
        boa:jit-t2)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::"
            ;;
        boa:jit-t2:*)
            local sub="${feat#jit-t2:}"
            if ! is_j7_submod "$sub"; then
                echo "Unknown j7_opt submodule '$sub'. Available: arith, collections, deopt, diff, gc, ic, inline, osr, strings" >&2
                exit 2
            fi
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::${sub}::"
            ;;
        boa:builtins)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_builtins"
            ;;
        boa:engine)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_core --lib"
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_engine --features jit --tests"
            ;;
        jit:t1)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j6_baseline::"
            ;;
        jit:t2)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::"
            ;;
        jit:diff)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::diff::"
            ;;
        jit:stress)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::" "" "BOA_T2_SYNC=1 BOA_DEOPT_STRESS=first"
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::" "" "BOA_T2_SYNC=1 BOA_GC_MOVE_ALL=1 BOA_HEAP_VERIFY=1"
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --lib tests::j7_opt::" "" "BOA_T2_SYNC=1 BOA_INVALIDATE_STRESS=1"
            ;;
        jit:fuzz-check)
            add_step "--manifest-path crates/boa/Cargo.toml -p boa_jit --features fuzz --lib tests::j7_opt::diff::"
            ;;
        jit:verve)
            add_step "-p verve --features jit --test jit"
            ;;
        *)
            return 1
            ;;
    esac
}

queue_module() {
    local mod="$1"
    local feat="${2:-}"
    if [ -n "$feat" ]; then
        if ! queue_feature "$mod" "$feat"; then
            echo "Unknown module/feature '$mod $feat'. Run 'scripts/test.sh list' to see valid options." >&2
            exit 2
        fi
        return 0
    fi
    case "$mod" in
        node)      for f in core crypto stream fs child sqlite; do queue_feature node "$f"; done ;;
        net)       for f in http1 cache h2 fetch transport proxy; do queue_feature net "$f"; done ;;
        modules)   for f in cjs esm ts code-cache npm; do queue_feature modules "$f"; done ;;
        isolation) for f in worlds workers vm embedder; do queue_feature isolation "$f"; done ;;
        web)       for f in events messaging origin idb; do queue_feature web "$f"; done ;;
        cli)       for f in cli permission wasm jit; do queue_feature cli "$f"; done ;;
        napi)      for f in p0 p1 p2 p3 conformance cli; do queue_feature napi "$f"; done ;;
        asar)      queue_feature asar "" ;;
        dom)       for f in core css load editing media web; do queue_feature dom "$f"; done ;;
        layout)    for f in taffy flow incremental css-matrix behavior; do queue_feature layout "$f"; done ;;
        electron)  for f in app ipc preload net system fixtures; do queue_feature electron "$f"; done ;;
        gpui)      for f in shell render window; do queue_feature gpui "$f"; done ;;
        gpu)       add_step "-p verve-gpu --lib --test gpu" ;;
        page)      add_step "-p verve-page --lib --test page" ;;
        webview)   add_step "-p verve-webview --lib" ;;
        browser)
            # Keep Rune and the default GPUI suite in separate feature sets.
            queue_feature browser window
            add_step "-p verve-browser --lib --test browser --test gpu_smoke --test check --test renderer_process --test renderer_process_interaction --test renderer_failure"
            ;;
        boa)       for f in heap mir masm regex jit-t1 jit-t2 builtins engine; do queue_feature boa "$f"; done ;;
        jit)       for f in t1 t2 diff verve; do queue_feature jit "$f"; done ;;
        *)
            echo "Unknown module '$mod'. Run 'scripts/test.sh list' to see valid modules." >&2
            exit 2
            ;;
    esac
}

run_steps() {
    local i
    for ((i = 0; i < ${#STEPS_CARGO[@]}; i++)); do
        local cargo_str="${STEPS_CARGO[$i]}"
        local test_str="${STEPS_TEST[$i]}"
        local env_str="${STEPS_ENV[$i]}"
        local has_harness="${STEPS_HARNESS[$i]}"

        local cmd=(cargo test)
        # shellcheck disable=SC2206
        cmd+=($cargo_str)

        local tail=()
        if [ -n "$test_str" ]; then
            # shellcheck disable=SC2206
            tail+=($test_str)
        fi
        if [ "${#EXTRA_ARGS[@]}" -gt 0 ]; then
            if [ "$has_harness" = "1" ]; then
                tail+=("${EXTRA_ARGS[@]}")
            else
                echo "[note] skipping extra test args for harness=false target ($cargo_str)"
            fi
        fi
        if [ "${#tail[@]}" -gt 0 ]; then
            cmd+=(-- "${tail[@]}")
        fi

        local prefix=""
        if [ -n "$env_str" ]; then
            prefix="$env_str "
        fi

        if [ "$DRY_RUN" = "1" ]; then
            echo "[dry-run] ${prefix}${cmd[*]}"
            continue
        fi

        echo "==> ${prefix}${cmd[*]}"
        if [ -n "$env_str" ]; then
            local env_pairs=()
            # shellcheck disable=SC2206
            env_pairs=($env_str)
            env "${env_pairs[@]}" "${cmd[@]}"
        else
            "${cmd[@]}"
        fi
    done
}

# 直接填充 run_changed 的局部数组，避免在 Git Bash 中每个变更文件都启动一个子进程。
map_path_to_targets() {
    local p="$1"
    case "$p" in
        crates/verve-http1/*)                    mapped=("net:http1") ;;
        crates/verve-net/tests/cache.rs)         mapped=("net:cache") ;;
        crates/verve-net/tests/http2.rs)         mapped=("net:h2") ;;
        crates/verve-net/*)                      mapped=("net:cache" "net:h2" "net:transport") ;;
        crates/verve-napi/*)                     mapped=("napi:") ;;
        crates/verve-asar/*)                     mapped=("asar:") ;;
        crates/verve-dom/tests/css/matrix.rs)    mapped=("dom:css-matrix") ;;
        crates/verve-dom/*)                      mapped=("dom:") ;;
        crates/verve-layout/*|crates/taffy/*)    mapped=("layout:") ;;
        crates/verve-browser-components/*|crates/verve-browser/tests/rune/components.rs|\
        crates/verve-browser/src/app/components.rs|crates/verve-browser/src/app/components/*|crates/verve-browser/src/app/tests/components.rs|crates/verve-browser/src/app/tests/components/*|\
        crates/verve-browser/src/ui/components.rs|crates/verve-browser/src/ui/components/*|\
        crates/verve-gpui/src/components.rs|crates/verve-gpui/src/components/*|\
        crates/verve-electron/src/api/browser_components.rs|crates/verve-electron/src/api/browser_components/*|\
        crates/verve-electron/tests/app/browser_components.rs|crates/verve-electron/tests/app/browser_components/*)
            mapped=("browser:components") ;;
        crates/verve-electron/*|tests/electron/*) mapped=("electron:") ;;
        crates/verve-gpui/*)                     mapped=("gpui:") ;;
        crates/verve-gpu/*)                      mapped=("gpu:") ;;
        crates/verve-page/*)                     mapped=("page:") ;;
        crates/verve-webview/*)                  mapped=("webview:") ;;
        crates/verve-browser/src/rune_ui/*|crates/verve-browser/tests/rune/*|crates/verve-browser/tests/rune.rs|crates/verve-browser/tests/fixtures/rune[.-]*)
            mapped=("browser:window") ;;
        crates/verve-setup/*)                    mapped=("browser:setup") ;;
        crates/verve-browser/*)                  mapped=("browser:") ;;
        crates/boa/core/heap/*)                  mapped=("boa:heap") ;;
        crates/boa/core/mir/*)                   mapped=("boa:mir") ;;
        crates/boa/core/masm/*)                  mapped=("boa:masm") ;;
        crates/boa/core/regex/*)                 mapped=("boa:regex") ;;
        crates/boa/core/jit/src/tests/j6_baseline*) mapped=("boa:jit-t1") ;;
        crates/boa/core/jit/src/tests/j7_opt/*.rs)
            local base="${p##*/}"
            local sub="${base%.rs}"
            if is_j7_submod "$sub"; then
                mapped=("boa:jit-t2:$sub")
            else
                mapped=("boa:jit-t2")
            fi
            ;;
        crates/boa/core/jit/src/tests/j7_opt*)   mapped=("boa:jit-t2") ;;
        crates/boa/core/jit/*|crates/boa/core/core/src/vm/jit.rs|crates/boa/core/jit_abi/*)
            mapped=("boa:jit-t1" "boa:jit-t2") ;;
        crates/boa/core/builtins/*)              mapped=("boa:builtins" "boa:engine") ;;
        crates/boa/*)                            mapped=("boa:engine") ;;
        crates/verve/src/crypto*|crates/verve/tests/node_io/crypto*) mapped=("node:crypto") ;;
        crates/verve/src/stream*|crates/verve/src/streams.rs|crates/verve/tests/node_io/stream*) mapped=("node:stream") ;;
        crates/verve/src/fs*|crates/verve/tests/fs.rs) mapped=("node:fs") ;;
        crates/verve/src/child_process*|crates/verve/tests/node_io/child_process.rs|crates/verve/tests/run_as_node.rs) mapped=("node:child") ;;
        crates/verve/tests/node_io.rs)           mapped=("node:crypto" "node:stream" "node:child") ;;
        crates/verve/src/sqlite*)                mapped=("node:sqlite") ;;
        crates/verve/src/network/proxy.rs|crates/verve/tests/net/proxy.rs) mapped=("net:proxy") ;;
        crates/verve/src/fetch*|crates/verve/src/browser_net*|crates/verve/tests/net/fetch*|crates/verve/tests/net/browser_net.rs) mapped=("net:fetch") ;;
        crates/verve/src/network/*|crates/verve/src/sockets.rs|crates/verve/src/transport.rs|crates/verve/tests/net/network.rs|crates/verve/tests/net/transport.rs|crates/verve/tests/net.rs) mapped=("net:transport") ;;
        crates/verve/src/modules.rs|crates/verve/src/cjs_exports.rs|crates/verve/src/module_hooks.rs|crates/verve/src/import_map.rs|crates/verve/src/package_json.rs|crates/verve/tests/modules_cli/module*) mapped=("modules:cjs") ;;
        crates/verve/src/esm*|crates/verve/tests/modules_cli/esm.rs) mapped=("modules:esm") ;;
        crates/verve/src/typescript.rs|crates/verve/tests/modules_cli/typescript.rs) mapped=("modules:ts") ;;
        crates/verve/src/code_cache*|crates/verve/tests/modules_cli/code_cache.rs) mapped=("modules:code-cache") ;;
        crates/verve/src/npm/*|crates/verve/tests/modules_cli/npm/*) mapped=("modules:npm") ;;
        crates/verve/src/world.rs|crates/verve/tests/isolation/world*) mapped=("isolation:worlds") ;;
        crates/verve/src/worker*|crates/verve/tests/isolation/worker*) mapped=("isolation:workers") ;;
        crates/verve/src/vm.rs|crates/verve/tests/isolation/vm.rs) mapped=("isolation:vm") ;;
        crates/verve/src/isolate.rs|crates/verve/src/embed.rs|crates/verve/src/hooks.rs|crates/verve/src/clone*|crates/verve/src/alloc_tag.rs|crates/verve/src/external_bytes.rs|crates/verve/tests/isolation/isolate.rs|crates/verve/tests/isolation/embedder_hooks.rs|crates/verve/tests/isolation/remote_port.rs|crates/verve/tests/isolation.rs) mapped=("isolation:embedder") ;;
        crates/verve/src/dom_events*|crates/verve/tests/web/web_events.rs) mapped=("web:events") ;;
        crates/verve/src/messaging*|crates/verve/tests/web/web_messaging.rs) mapped=("web:messaging") ;;
        crates/verve/src/origin.rs|crates/verve/tests/web/origin.rs) mapped=("web:origin") ;;
        crates/verve/src/indexeddb*|crates/verve/tests/web/indexeddb.rs) mapped=("web:idb") ;;
        crates/verve/tests/web.rs)               mapped=("web:") ;;
        crates/verve/src/bin/verve.rs|crates/verve/src/cli*|crates/verve/src/js_profile.rs|crates/verve/tests/modules_cli/cli.rs|crates/verve/tests/modules_cli/js_profile.rs|crates/verve/tests/modules_cli/rebon.rs) mapped=("cli:cli") ;;
        crates/verve/src/permission.rs|crates/verve/tests/modules_cli/permission.rs) mapped=("cli:permission") ;;
        crates/verve/src/wasm.rs|crates/verve/tests/modules_cli/wasm.rs) mapped=("cli:wasm") ;;
        crates/verve/tests/modules_cli.rs)       mapped=("modules:" "cli:") ;;
        crates/verve/tests/jit.rs|crates/verve/examples/jit_probe.rs) mapped=("cli:jit") ;;
        crates/verve/build.rs|crates/verve/src/addon.rs|crates/verve/tests/napi_suite*) mapped=("napi:cli") ;;
        crates/verve/*)                          mapped=("node:core") ;;
        *)                                       mapped=() ;;
    esac
}

run_changed() {
    local base="${1:-}"
    if [ -z "$base" ]; then
        for cand in origin/main main HEAD~1; do
            if git rev-parse --verify --quiet "${cand}^{commit}" >/dev/null 2>&1; then
                base="$cand"
                break
            fi
        done
    fi

    local raw_files=()
    if [ -n "$base" ]; then
        local diff_out=""
        if ! diff_out="$(git diff --name-only "${base}...HEAD" 2>/dev/null)"; then
            diff_out="$(git diff --name-only "$base" 2>/dev/null || true)"
        fi
        while IFS= read -r line; do
            [ -n "$line" ] && raw_files+=("$line")
        done <<< "$diff_out"
    fi

    while IFS= read -r line; do
        [ "${#line}" -ge 4 ] || continue
        local path="${line:3}"
        if [[ "$path" == *" -> "* ]]; then
            path="${path##* -> }"
        fi
        path="${path#\"}"
        path="${path%\"}"
        [ -n "$path" ] && raw_files+=("$path")
    done < <(git status --porcelain -uall 2>/dev/null || true)

    if [ "${#raw_files[@]}" -eq 0 ]; then
        echo "No changed files detected (base: ${base:-none}). Nothing to test."
        return 0
    fi

    # Deduplicate changed files
    local files=()
    while IFS= read -r line; do
        [ -n "$line" ] && files+=("$line")
    done < <(printf '%s\n' "${raw_files[@]}" | sort -u)

    local targets=()
    local whole_mods=" "
    local unmapped=()
    local has_all_j7=0

    local f t
    local mapped=()
    for f in "${files[@]}"; do
        map_path_to_targets "$f"
        if [ "${#mapped[@]}" -eq 0 ]; then
            unmapped+=("$f")
            continue
        fi
        for t in "${mapped[@]}"; do
            local m="${t%%:*}"
            local feat="${t#*:}"
            [ -z "$feat" ] && whole_mods+="$m "
            [ "$t" = "boa:jit-t2" ] && has_all_j7=1
            local seen=0
            local existing
            for existing in "${targets[@]:-}"; do
                if [ "$existing" = "$t" ]; then seen=1; break; fi
            done
            [ "$seen" = "0" ] && targets+=("$t")
        done
    done

    local final_targets=()
    for t in "${targets[@]:-}"; do
        [ -n "$t" ] || continue
        local m="${t%%:*}"
        local feat="${t#*:}"
        # The default browser suite does not enable the optional GPUI and Electron hosts.
        if [ "$t" != "browser:components" ] && [ -n "$feat" ] && [[ "$whole_mods" == *" $m "* ]]; then
            continue
        fi
        if [ "$has_all_j7" = "1" ] && [[ "$t" == boa:jit-t2:* ]]; then
            continue
        fi
        final_targets+=("$t")
    done

    echo "Changed files: ${#files[@]} (base: ${base:-none})"
    if [ "${#unmapped[@]}" -gt 0 ]; then
        echo "Ignored non-test paths (${#unmapped[@]}): ${unmapped[*]}"
    fi
    if [ "${#final_targets[@]}" -eq 0 ]; then
        echo "No test modules affected by current changes."
        return 0
    fi

    local labels=()
    for t in "${final_targets[@]}"; do
        local m="${t%%:*}"
        local feat="${t#*:}"
        if [ -n "$feat" ]; then labels+=("$m $feat"); else labels+=("$m"); fi
    done
    local joined=""
    local lbl
    for lbl in "${labels[@]}"; do
        if [ -n "$joined" ]; then joined+=", $lbl"; else joined="$lbl"; fi
    done
    echo "Selected targets (${#final_targets[@]}): $joined"

    for t in "${final_targets[@]}"; do
        local m="${t%%:*}"
        local feat="${t#*:}"
        queue_module "$m" "$feat"
    done
    run_steps
}

# --- Argument parsing ---
POSITIONAL=()
AFTER_DASH=0
while [ $# -gt 0 ]; do
    if [ "$AFTER_DASH" = "1" ]; then
        EXTRA_ARGS+=("$1")
        shift
        continue
    fi
    case "$1" in
        --)
            AFTER_DASH=1
            shift
            ;;
        --dry-run|-n)
            DRY_RUN=1
            shift
            ;;
        --help|-h|help)
            show_usage
            exit 0
            ;;
        -*)
            EXTRA_ARGS+=("$1")
            shift
            ;;
        *)
            if [ "${#POSITIONAL[@]}" -ge 2 ]; then
                EXTRA_ARGS+=("$1")
            else
                POSITIONAL+=("$1")
            fi
            shift
            ;;
    esac
done

if [ "${#POSITIONAL[@]}" -eq 0 ]; then
    show_usage
    exit 0
fi

CMD="${POSITIONAL[0]}"
ARG2="${POSITIONAL[1]:-}"

case "$CMD" in
    list)
        show_list
        ;;
    changed)
        run_changed "$ARG2"
        ;;
    *)
        queue_module "$CMD" "$ARG2"
        run_steps
        ;;
esac
