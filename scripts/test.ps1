# Module- and feature-scoped test runner for Verve (zero external dependencies).
#
# Usage:
#   scripts/test.ps1 list
#   scripts/test.ps1 <module> [feature] [--dry-run] [-- <extra cargo test args>]
#   scripts/test.ps1 changed [base] [--dry-run] [-- <extra cargo test args>]
#
# Examples:
#   scripts/test.ps1 browser window
#   scripts/test.ps1 browser components
#   scripts/test.ps1 net http1
#   scripts/test.ps1 boa jit-t2:arith -- --nocapture
#   scripts/test.ps1 changed main --dry-run

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

$ModuleCatalog = [ordered]@{
    node = [ordered]@{
        summary  = "Node.js core built-ins (verve crate)"
        sources  = "crates/verve/src/{node,assert,buffer,encoding,util,intl,zlib,events,blob,path,os,process,crypto,stream,streams,fs,child_process,sqlite}*"
        features = [ordered]@{
            core   = "Core Node runtime, buffer, encoding, util, intl, zlib, events, stack, symbols"
            crypto = "Node & WebCrypto symmetric/asymmetric/encrypted/X.509 tests"
            stream = "Node streams and WHATWG Web Streams"
            fs     = "Filesystem sync/async APIs and POSIX/Windows semantics"
            child  = "child_process spawn/exec/fork/IPC and ELECTRON_RUN_AS_NODE"
            sqlite = "Native node:sqlite (DatabaseSync, StatementSync, backup)"
        }
    }
    net = [ordered]@{
        summary  = "HTTP/1 parser, network service pool/cache/TLS/H2, fetch and proxy"
        sources  = "crates/verve-http1/, crates/verve-net/, crates/verve/src/{network,fetch,browser_net,sockets,transport}*"
        features = [ordered]@{
            http1     = "verve-http1 HTTP/1 message parser unit tests"
            cache     = "verve-net HTTP cache integration tests"
            h2        = "verve-net HTTP/2 framing, CONTINUATION, flow control, and reconnect tests"
            fetch     = "Fetch API, network fetch, and browser_net host hooks"
            transport = "verve-net pool/exchange/backpressure/tls + verve network & transport"
            proxy     = "HTTP/HTTPS/SOCKS proxy selection and routing"
        }
    }
    modules = [ordered]@{
        summary  = "CJS/ESM loaders, TypeScript strip/transform, code cache, and npm installer"
        sources  = "crates/verve/src/{modules,cjs_exports,esm*,import_map,module_hooks,package_json,typescript,code_cache*,npm}*"
        features = [ordered]@{
            cjs          = "CommonJS require, module hooks, and host module sources"
            esm          = "ECMAScript modules, TLA, cycles, and CJS interop"
            ts           = "TypeScript stripping and transform (oxc)"
            "code-cache" = "Bytecode cache serialization, packs, permissions, and sweep"
            npm          = "Built-in npm dependency resolver and tarball installer"
        }
    }
    isolation = [ordered]@{
        summary  = "Worlds, Web/Node workers, node:vm, isolates, and embedder hooks"
        sources  = "crates/verve/src/{world,worker*,vm,isolate,embed,hooks,clone,alloc_tag,external_bytes}*"
        features = [ordered]@{
            worlds   = "Isolated JS worlds and world module loading rules"
            workers  = "Worker threads, confinement, and host-sourced worker scripts"
            vm       = "node:vm contexts and script execution"
            embedder = "Isolate lifecycle, embedder hooks, and cross-isolate MessagePorts"
        }
    }
    web = [ordered]@{
        summary  = "Web platform primitives in verve crate (events, messaging, origin, IndexedDB)"
        sources  = "crates/verve/src/{dom_events,messaging,origin,indexeddb,web,navigator}*"
        features = [ordered]@{
            events    = "DOM Event / EventTarget / CustomEvent semantics"
            messaging = "MessageChannel / MessagePort / structured clone"
            origin    = "WHATWG Origin parsing and comparisons"
            idb       = "IndexedDB transactions, indices, and persistence"
        }
    }
    cli = [ordered]@{
        summary  = "Verve CLI runner, permission model, JS profiler, WebAssembly, and JIT integration"
        sources  = "crates/verve/src/bin/verve.rs, crates/verve/src/{cli*,permission,js_profile,wasm}.rs, crates/verve/tests/jit.rs"
        features = [ordered]@{
            cli        = "CLI flags, profiler output, and Rebon acceptance harness"
            permission = "Runtime permission flags and confinement checks"
            wasm       = "WebAssembly (wasmi) runtime integration"
            jit        = "Verve JIT integration tests (--features jit)"
        }
    }
    napi = [ordered]@{
        summary  = "Node-API (N-API v10) native addon runtime and CLI loading"
        sources  = "crates/verve-napi/, crates/verve/build.rs, crates/verve/src/addon.rs, crates/verve/tests/napi*.rs"
        features = [ordered]@{
            p0          = "N-API P0 core addon tests"
            p1          = "N-API P1 addon tests"
            p2          = "N-API P2 addon tests"
            p3          = "N-API P3 addon tests"
            conformance = "verve-napi unit + addon conformance suite"
            cli         = "Root verve CLI .node loading and N-API ecosystem gaps"
        }
    }
    asar = [ordered]@{
        summary  = "Electron ASAR archive reader/writer (verve-asar)"
        sources  = "crates/verve-asar/"
        features = [ordered]@{}
    }
    dom = [ordered]@{
        summary  = "DOM tree, CSS cascade, page loader, editing, media, and Web APIs (verve-dom)"
        sources  = "crates/verve-dom/"
        features = [ordered]@{
            core         = "DOM arena, basics, collections, shadow, custom elements, observers, XML"
            css          = "CSS cascade, values, variables, layers, logical, pseudo, animations, restyle oracle"
            "css-matrix" = "Modern CSS capability matrix & regression probes (css::matrix)"
            load         = "HTML/script loader, frames, realms, worlds, React/turndown/dsh integration"
            editing      = "contenteditable, editors, input, IME, selection, clipboard, drag, forms"
            media        = "Canvas 2D, media playback hooks, and MSE"
            web          = "DOM fetch, XHR, CORS, cookies, origin, permissions, transport, messaging"
        }
    }
    layout = [ordered]@{
        summary  = "Box layout engine, incremental layout, CSS feature matrix, and behavior (verve-layout)"
        sources  = "crates/verve-layout/, crates/taffy/"
        features = [ordered]@{
            taffy        = "Local CSS layout algorithm unit tests"
            flow         = "Core unit tests, geometry, inline, logical, markers, pseudo boxes, text, controls"
            incremental  = "Incremental layout, subtree, images, lists, and pseudo updates"
            "css-matrix" = "CSS feature matrix integration suite"
            behavior     = "Layout behavior and Chromium oracle checks"
        }
    }
    electron = [ordered]@{
        summary  = "Headless Electron runtime, IPC, preload, net/protocol, system APIs, and fixtures"
        sources  = "crates/verve-electron/, tests/electron/"
        features = [ordered]@{
            app      = "app, BrowserWindow, webContents, lifecycle, shell contract, and core bindings"
            ipc      = "ipcMain/ipcRenderer, frames, iframes, page loads, and workers"
            preload  = "preload, contextBridge, realm modules, and isolate/script code cache"
            net      = "net.request, custom protocols, sessions/cookies, and webRequest schemes"
            system   = "system_a, menu, devtools, inspector, profiler, forms, geometry, input"
            fixtures = "Headless Electron fixture app suite (tests/electron/apps)"
        }
    }
    gpui = [ordered]@{
        summary  = "GPUI shell & headless-safe rendering tests (auto-sets VERVE_NO_SYSTEM_DIALOGS=1)"
        sources  = "crates/verve-gpui/"
        features = [ordered]@{
            shell  = "Headless GPUI shell, keymap, CLI binary, and welcome-drop tests"
            render = "GPUI rendering, boxes, forms, images, lists, masks, and text tests"
            window = "Real-window, menu/tray, inspector, frame pacing, and idle-CPU tests"
        }
    }
    gpu = [ordered]@{
        summary  = "Offscreen wgpu WebGPU/WebGL engine, surface lifecycle, and GLSL->WGSL (verve-gpu)"
        sources  = "crates/verve-gpu/"
        features = [ordered]@{
            parse   = "WebGPU string enum parsing and format round-trips"
            surface = "OffscreenSurface sizing, configure/resize lifecycle, and readback checks"
            webgpu  = "WebGpuEngine handles, buffer mapping, encoder/pass validation, and error scopes"
            webgl   = "WebGlContext state machine, error queue, FBO/buffer/texture/program validation"
            glsl    = "GLSL ES 1.00/3.00 -> WGSL translator and preprocessor errors"
        }
    }
    page = [ordered]@{
        summary  = "Shared page engine: PageLayout, PageImages, MediaFetchBroker, input dispatch (verve-page)"
        sources  = "crates/verve-page/"
        features = [ordered]@{
            layout = "PageLayout incremental updates, box queries, scroll glides, and hibernate/restore"
            images = "PageImages async decode pool, SVG/canvas sync, budgets, and purge_hidden"
            media  = "MediaFetchBroker 206 range streaming, chunk cache, MSE, and mock media"
            input  = "dispatch_person_input keys, IME, pointer/contextmenu, and form controls"
        }
    }
    webview = [ordered]@{
        summary  = "GPUI webview component: DomView, AppRegion, keymap, frame_stats, screenshot (verve-webview)"
        sources  = "crates/verve-webview/"
        features = [ordered]@{
            dom        = "DomView, DomElement, AppRegion drag areas, and FrameStats"
            input      = "keymap, keyboard/pointer/wheel/IME input, echo, controls, popup, picker, drop"
            screenshot = "Offscreen tiny-skia screenshot rasterizer, pictures, masks, and effects"
            plan       = "DisplayList viewport planning, text measurer, font names, and bench helpers"
        }
    }
    browser = [ordered]@{
        summary  = "Standalone multi-tab zero-trust browser shell (verve-browser)"
        sources  = "crates/verve-browser/, crates/verve-browser-components/, crates/verve-setup/"
        features = [ordered]@{
            window      = "Rune headless window scripts, screenshots, and frontend unit tests"
            components  = "Browser layout, GPUI, Electron feature on/off, and headless Rune"
            setup       = "Verve Browser native installer unit & E2E tests (verve-setup)"
            tabs        = "Multi-tab lifecycle, switching/closing, background discard policy, and history"
            policy      = "Address bar URL normalization, disallowed scheme blocking, cookies, proxy, sandbox"
            guest       = "WebPageGuest isolate lifecycle, media integration, FOUC, and code cache"
            "gpu-smoke" = "Browser WebGL/WebGPU offscreen GPU smoke integration tests"
        }
    }
    boa = [ordered]@{
        summary  = "Boa JS engine & JIT v2 workspace (--manifest-path crates/boa/Cargo.toml)"
        sources  = "crates/boa/"
        features = [ordered]@{
            heap     = "boa_heap Immix GC and cell runtime"
            mir      = "boa_mir SSA IR, verifier, passes, and Cranelift lowering"
            masm     = "boa_masm macro-assembler and executable memory"
            regex    = "boa_regex bytecode compiler and backtracking VM"
            "jit-t1" = "boa_jit T1 baseline JIT tests (tests::j6_baseline)"
            "jit-t2" = "boa_jit T2 optimizing JIT tests (tests::j7_opt::, or jit-t2:<arith|collections|deopt|diff|gc|ic|inline|osr|strings>)"
            builtins = "boa_builtins standard library built-in unit tests"
            engine   = "boa_core library unit tests + boa_engine facade integration tests"
        }
    }
    jit = [ordered]@{
        summary  = "Dedicated JIT v2 verification: T1/T2 suites, differential checks, stress matrix, and jit+fuzz"
        sources  = "crates/boa/core/{jit,jit_abi,mir,masm}/, crates/boa/core/core/src/vm/jit.rs, crates/verve/tests/jit.rs"
        features = [ordered]@{
            t1           = "boa_jit T1 baseline JIT tests (tests::j6_baseline)"
            t2           = "boa_jit T2 optimizing JIT tests (tests::j7_opt)"
            diff         = "Deterministic multi-seed T0 == T1 == T2 differential suite (j7_opt::diff)"
            stress       = "T2 stress matrix: DEOPT_STRESS=first, GC_MOVE_ALL+HEAP_VERIFY, INVALIDATE_STRESS"
            "fuzz-check" = "Verify boa_jit --features fuzz compiles and runs JIT with unlimited budget"
            verve        = "Root verve --features jit --test jit integration suite"
        }
    }
}

$J7Submodules = @("arith", "collections", "deopt", "diff", "gc", "ic", "inline", "osr", "strings")

function Show-Usage {
    Write-Host "Verve scoped test runner"
    Write-Host ""
    Write-Host "Usage:"
    Write-Host "  scripts/test.ps1 list"
    Write-Host "  scripts/test.ps1 <module> [feature] [--dry-run] [-- <extra cargo test args>]"
    Write-Host "  scripts/test.ps1 changed [base] [--dry-run] [-- <extra cargo test args>]"
    Write-Host ""
    Write-Host "Use 'scripts/test.ps1 browser window' for headless Rune window tests."
    Write-Host "Run 'scripts/test.ps1 list' to view all modules, features, and source mappings."
}

function Show-List {
    Write-Host "Available modules and features:"
    Write-Host ""
    foreach ($modName in $ModuleCatalog.Keys) {
        $entry = $ModuleCatalog[$modName]
        Write-Host ("{0,-11} {1}" -f $modName, $entry.summary) -ForegroundColor Cyan
        Write-Host ("            sources: {0}" -f $entry.sources)
        if ($entry.features.Count -eq 0) {
            Write-Host "            features: (default crate test suite)"
        } else {
            foreach ($featName in $entry.features.Keys) {
                Write-Host ("            - {0,-12} {1}" -f $featName, $entry.features[$featName])
            }
        }
        Write-Host ""
    }
}

function New-Step {
    param(
        [string[]]$CargoArgs,
        [string[]]$TestArgs = @(),
        [System.Collections.IDictionary]$EnvVars = [ordered]@{},
        [bool]$HasHarness = $true
    )
    return [PSCustomObject]@{
        CargoArgs  = $CargoArgs
        TestArgs   = $TestArgs
        EnvVars    = $EnvVars
        HasHarness = $HasHarness
    }
}

function Get-FeatureSteps {
    param(
        [string]$Module,
        [string]$Feature
    )

    switch ($Module) {
        "node" {
            switch ($Feature) {
                "core" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "buffer")),
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "encoding")),
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "intl")),
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "path")),
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "querystring")),
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "zlib")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "core"))
                    )
                }
                "crypto" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "crypto")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "node_io") -TestArgs @("crypto::", "crypto_asymmetric::", "crypto_encrypted::", "crypto_x509::"))
                    )
                }
                "stream" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "stream")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "node_io") -TestArgs @("stream::", "streams::", "stream_web::"))
                    )
                }
                "fs" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "fs")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "fs"))
                    )
                }
                "child" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "child_process")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "node_io", "child_process::")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "run_as_node") -HasHarness $false)
                    )
                }
                "sqlite" {
                    return @((New-Step -CargoArgs @("-p", "verve", "--lib", "sqlite::")))
                }
            }
        }
        "net" {
            switch ($Feature) {
                "http1" { return @((New-Step -CargoArgs @("-p", "verve-http1"))) }
                "cache" { return @((New-Step -CargoArgs @("-p", "verve-net", "--test", "cache"))) }
                "h2"    { return @((New-Step -CargoArgs @("-p", "verve-net", "--test", "http2"))) }
                "fetch" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "fetch")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "net") -TestArgs @("fetch::", "fetch_network::", "browser_net::"))
                    )
                }
                "transport" {
                    return @(
                        (New-Step -CargoArgs @(
                            "-p", "verve-net", "--lib",
                            "--test", "pool", "--test", "exchange", "--test", "backpressure",
                            "--test", "tls"
                        )),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "net") -TestArgs @("network::", "transport::"))
                    )
                }
                "proxy" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "network::proxy")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "net", "proxy::"))
                    )
                }
            }
        }
        "modules" {
            switch ($Feature) {
                "cjs" {
                    return @((New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli") -TestArgs @("modules::", "module_hooks::", "module_source::")))
                }
                "esm" { return @((New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli", "esm::"))) }
                "ts"  { return @((New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli", "typescript::"))) }
                "code-cache" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "code_cache") -TestArgs @("--test-threads=1")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli", "code_cache::"))
                    )
                }
                "npm" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "npm")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli", "npm::"))
                    )
                }
            }
        }
        "isolation" {
            switch ($Feature) {
                "worlds"   { return @((New-Step -CargoArgs @("-p", "verve", "--test", "isolation") -TestArgs @("worlds::", "world_modules::"))) }
                "workers"  { return @((New-Step -CargoArgs @("-p", "verve", "--test", "isolation") -TestArgs @("worker::", "worker_confinement::", "worker_source::"))) }
                "vm"       { return @((New-Step -CargoArgs @("-p", "verve", "--test", "isolation", "vm::"))) }
                "embedder" { return @((New-Step -CargoArgs @("-p", "verve", "--test", "isolation") -TestArgs @("isolate::", "embedder_hooks::", "remote_port::"))) }
            }
        }
        "web" {
            switch ($Feature) {
                "events"    { return @((New-Step -CargoArgs @("-p", "verve", "--test", "web", "web_events::"))) }
                "messaging" { return @((New-Step -CargoArgs @("-p", "verve", "--test", "web", "web_messaging::"))) }
                "origin"    {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "origin")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "web", "origin::"))
                    )
                }
                "idb" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "indexeddb")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "web", "indexeddb::"))
                    )
                }
            }
        }
        "cli" {
            switch ($Feature) {
                "cli" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "cli")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli") -TestArgs @("cli::", "js_profile::", "rebon::"))
                    )
                }
                "permission" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve", "--lib", "permission")),
                        (New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli", "permission::"))
                    )
                }
                "wasm" { return @((New-Step -CargoArgs @("-p", "verve", "--test", "modules_cli", "wasm::"))) }
                "jit"  { return @((New-Step -CargoArgs @("-p", "verve", "--features", "jit", "--test", "jit"))) }
            }
        }
        "napi" {
            switch ($Feature) {
                "p0"          { return @((New-Step -CargoArgs @("-p", "verve-napi", "--test", "addon_p0"))) }
                "p1"          { return @((New-Step -CargoArgs @("-p", "verve-napi", "--test", "addon_p1"))) }
                "p2"          { return @((New-Step -CargoArgs @("-p", "verve-napi", "--test", "addon_p2"))) }
                "p3"          { return @((New-Step -CargoArgs @("-p", "verve-napi", "--test", "addon_p3"))) }
                "conformance" { return @((New-Step -CargoArgs @("-p", "verve-napi", "--lib", "--test", "addon_conformance"))) }
                "cli"         { return @((New-Step -CargoArgs @("-p", "verve", "--test", "napi_suite"))) }
            }
        }
        "asar" {
            if ([string]::IsNullOrEmpty($Feature)) {
                return @((New-Step -CargoArgs @("-p", "verve-asar")))
            }
        }
        "dom" {
            switch ($Feature) {
                "core"       { return @((New-Step -CargoArgs @("-p", "verve-dom", "--features", "node", "--lib", "--test", "dom"))) }
                "css"        { return @((New-Step -CargoArgs @("-p", "verve-dom", "--test", "css"))) }
                "css-matrix" { return @((New-Step -CargoArgs @("-p", "verve-dom", "--test", "css", "matrix::"))) }
                "load"       { return @((New-Step -CargoArgs @("-p", "verve-dom", "--test", "loading"))) }
                "editing"    { return @((New-Step -CargoArgs @("-p", "verve-dom", "--test", "events"))) }
                "media"      { return @((New-Step -CargoArgs @("-p", "verve-dom", "--test", "canvas_media"))) }
                "web"        { return @((New-Step -CargoArgs @("-p", "verve-dom", "--test", "web_apis"))) }
            }
        }
        "layout" {
            switch ($Feature) {
                "taffy"       { return @((New-Step -CargoArgs @("--manifest-path", "crates/taffy/Cargo.toml", "--locked", "--lib"))) }
                "flow"        { return @((New-Step -CargoArgs @("-p", "verve-layout", "--lib", "--test", "flow"))) }
                "incremental" { return @((New-Step -CargoArgs @("-p", "verve-layout", "--test", "incremental"))) }
                "css-matrix"  { return @((New-Step -CargoArgs @("-p", "verve-layout", "--test", "css_feature_matrix"))) }
                "behavior"    { return @((New-Step -CargoArgs @("-p", "verve-layout", "--test", "behavior"))) }
            }
        }
        "electron" {
            switch ($Feature) {
                "app"      { return @((New-Step -CargoArgs @("-p", "verve-electron", "--lib", "--test", "app"))) }
                "ipc"      { return @((New-Step -CargoArgs @("-p", "verve-electron", "--test", "ipc"))) }
                "preload"  { return @((New-Step -CargoArgs @("-p", "verve-electron", "--test", "security_asar"))) }
                "net"      { return @((New-Step -CargoArgs @("-p", "verve-electron", "--test", "net_session"))) }
                "system"   { return @((New-Step -CargoArgs @("-p", "verve-electron", "--test", "window"))) }
                "fixtures" { return @((New-Step -CargoArgs @("-p", "verve-electron", "--test", "fixtures"))) }
            }
        }
        "gpui" {
            switch ($Feature) {
                "shell"  { return @((New-Step -CargoArgs @("-p", "verve-gpui", "--lib", "--test", "shell") -EnvVars @{ VERVE_NO_SYSTEM_DIALOGS = "1" })) }
                "render" { return @((New-Step -CargoArgs @("-p", "verve-gpui", "--test", "render") -EnvVars @{ VERVE_NO_SYSTEM_DIALOGS = "1" })) }
                "window" { return @((New-Step -CargoArgs @("-p", "verve-gpui", "--test", "window") -EnvVars @{ VERVE_NO_SYSTEM_DIALOGS = "1" })) }
            }
        }
        "gpu" {
            switch ($Feature) {
                "parse"   { return @((New-Step -CargoArgs @("-p", "verve-gpu", "--test", "gpu", "parse::"))) }
                "surface" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--lib", "surface::")),
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--test", "gpu", "surface::"))
                    )
                }
                "webgpu" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--lib", "webgpu::")),
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--test", "gpu", "webgpu::"))
                    )
                }
                "webgl" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--lib", "webgl::")),
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--test", "gpu", "webgl::"))
                    )
                }
                "glsl" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--lib", "glsl::")),
                        (New-Step -CargoArgs @("-p", "verve-gpu", "--test", "gpu", "glsl::"))
                    )
                }
            }
        }
        "page" {
            switch ($Feature) {
                "layout" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-page", "--lib", "layout::")),
                        (New-Step -CargoArgs @("-p", "verve-page", "--test", "page", "layout::"))
                    )
                }
                "images" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-page", "--lib") -TestArgs @("images::", "frames::", "allocator::")),
                        (New-Step -CargoArgs @("-p", "verve-page", "--test", "page", "images::"))
                    )
                }
                "media" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-page", "--lib", "media::")),
                        (New-Step -CargoArgs @("-p", "verve-page", "--test", "page", "media_broker::"))
                    )
                }
                "input" { return @((New-Step -CargoArgs @("-p", "verve-page", "--test", "page", "input::"))) }
            }
        }
        "webview" {
            switch ($Feature) {
                "dom"        { return @((New-Step -CargoArgs @("-p", "verve-webview", "--lib") -TestArgs @("dom_view::", "dom_element::", "app_region::", "frame_stats::"))) }
                "input"      { return @((New-Step -CargoArgs @("-p", "verve-webview", "--lib") -TestArgs @("keymap::", "input::", "ime::", "support_tests::", "hit_tests::", "cursor::", "wheel::", "echo::", "controls::", "popup::", "picker::", "drop::", "link::"))) }
                "screenshot" { return @((New-Step -CargoArgs @("-p", "verve-webview", "--lib") -TestArgs @("screenshot::", "raster::", "effects_bake::", "pictures::"))) }
                "plan"       { return @((New-Step -CargoArgs @("-p", "verve-webview", "--lib") -TestArgs @("plan::", "text_measurer::", "font_name::", "bench::"))) }
            }
        }
        "browser" {
            switch ($Feature) {
                "components" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-browser-components")),
                        (New-Step -CargoArgs @("-p", "verve-browser", "--lib") -TestArgs @("components")),
                        (New-Step -CargoArgs @("-p", "verve-gpui", "--features", "browser-components", "--lib") -TestArgs @("components") -EnvVars @{ VERVE_NO_SYSTEM_DIALOGS = "1" }),
                        (New-Step -CargoArgs @("-p", "verve-electron", "--features", "browser-components", "--test", "app") -TestArgs @("browser_components")),
                        (New-Step -CargoArgs @("-p", "verve-electron", "--test", "app") -TestArgs @("browser_components")),
                        (New-Step -CargoArgs @("-p", "verve-browser", "--no-default-features", "--features", "rune,web,devtools,renderer-process", "--test", "rune") -TestArgs @("components::"))
                    )
                }
                "window" {
                    return @((New-Step -CargoArgs @(
                        "-p", "verve-browser", "--no-default-features", "--features", "rune,web,devtools,renderer-process",
                        "--bin", "verve-browser-rune", "--test", "rune",
                        "--test", "renderer_process", "--test", "renderer_process_interaction", "--test", "renderer_failure"
                    )))
                }
                "tabs" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-browser", "--lib") -TestArgs @("app::", "discard::", "history::")),
                        (New-Step -CargoArgs @("-p", "verve-browser", "--test", "browser") -TestArgs @("tabs_lifecycle::", "discard_history::"))
                    )
                }
                "policy" {
                    return @(
                        (New-Step -CargoArgs @("-p", "verve-browser", "--lib") -TestArgs @("url_bar::", "address_bar::", "cookies::", "proxy::")),
                        (New-Step -CargoArgs @("-p", "verve-browser", "--test", "browser") -TestArgs @("url_policy::", "sandbox::"))
                    )
                }
                "guest"     { return @((New-Step -CargoArgs @("-p", "verve-browser", "--lib", "page_guest::"))) }
                "gpu-smoke" { return @((New-Step -CargoArgs @("-p", "verve-browser", "--test", "gpu_smoke"))) }
                "setup"     { return @((New-Step -CargoArgs @("-p", "verve-setup"))) }
                # Backwards-compatible aliases for pre-T4 sub-feature invocations.
                "gpu"     { return @((New-Step -CargoArgs @("-p", "verve-gpu", "--lib", "--test", "gpu"))) }
                "page"    { return @((New-Step -CargoArgs @("-p", "verve-page", "--lib", "--test", "page"))) }
                "webview" { return @((New-Step -CargoArgs @("-p", "verve-webview", "--lib"))) }
                "browser" { return Get-ModuleSteps -Module "browser" -Feature "" }
            }
        }
        "boa" {
            if ($Feature -like "jit-t2:*") {
                $sub = $Feature.Substring(7)
                if ($sub -notin $J7Submodules) {
                    Write-Error "Unknown j7_opt submodule '$sub'. Available: $($J7Submodules -join ', ')"
                    exit 2
                }
                return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::${sub}::")))
            }
            switch ($Feature) {
                "heap"   { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_heap"))) }
                "mir"    { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_mir"))) }
                "masm"   { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_masm"))) }
                "regex"  { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_regex"))) }
                "jit-t1"   { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j6_baseline::"))) }
                "jit-t2"   { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::"))) }
                "builtins" { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_builtins"))) }
                "engine" {
                    return @(
                        (New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_core", "--lib")),
                        (New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_engine", "--features", "jit", "--tests"))
                    )
                }
            }
        }
        "jit" {
            switch ($Feature) {
                "t1"   { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j6_baseline::"))) }
                "t2"   { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::"))) }
                "diff" { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::diff::"))) }
                "stress" {
                    return @(
                        (New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::") -EnvVars ([ordered]@{ BOA_T2_SYNC = "1"; BOA_DEOPT_STRESS = "first" })),
                        (New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::") -EnvVars ([ordered]@{ BOA_T2_SYNC = "1"; BOA_GC_MOVE_ALL = "1"; BOA_HEAP_VERIFY = "1" })),
                        (New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--lib", "tests::j7_opt::") -EnvVars ([ordered]@{ BOA_T2_SYNC = "1"; BOA_INVALIDATE_STRESS = "1" }))
                    )
                }
                "fuzz-check" { return @((New-Step -CargoArgs @("--manifest-path", "crates/boa/Cargo.toml", "-p", "boa_jit", "--features", "fuzz", "--lib", "tests::j7_opt::diff::"))) }
                "verve"      { return @((New-Step -CargoArgs @("-p", "verve", "--features", "jit", "--test", "jit"))) }
            }
        }
    }
    return $null
}

function Get-ModuleSteps {
    param(
        [string]$Module,
        [string]$Feature
    )
    if (-not $ModuleCatalog.Contains($Module)) {
        Write-Host "Unknown module '$Module'. Run 'scripts/test.ps1 list' to see valid modules." -ForegroundColor Red
        exit 2
    }
    if (-not [string]::IsNullOrEmpty($Feature)) {
        $steps = Get-FeatureSteps -Module $Module -Feature $Feature
        if ($null -eq $steps) {
            $valid = if ($ModuleCatalog[$Module].features.Count -gt 0) {
                ($ModuleCatalog[$Module].features.Keys -join ", ")
            } else { "(none)" }
            Write-Host "Unknown feature '$Feature' for module '$Module'. Valid features: $valid" -ForegroundColor Red
            exit 2
        }
        return $steps
    }

    # Single-pass shortcuts for self-contained crates so running a whole module avoids spawning
    # multiple redundant cargo invocations.
    switch ($Module) {
        "gpu"     { return @((New-Step -CargoArgs @("-p", "verve-gpu", "--lib", "--test", "gpu"))) }
        "page"    { return @((New-Step -CargoArgs @("-p", "verve-page", "--lib", "--test", "page"))) }
        "webview" { return @((New-Step -CargoArgs @("-p", "verve-webview", "--lib"))) }
        "browser" {
            # Keep Rune and the default GPUI suite in separate feature sets.
            return @(
                Get-FeatureSteps -Module "browser" -Feature "window"
                New-Step -CargoArgs @(
                    "-p", "verve-browser", "--lib", "--test", "browser", "--test", "gpu_smoke",
                    "--test", "check", "--test", "renderer_process", "--test", "renderer_process_interaction", "--test", "renderer_failure"
                )
            )
        }
        "dom" {
            $all = @()
            foreach ($f in @("core", "css", "load", "editing", "media", "web")) {
                $all += Get-FeatureSteps -Module "dom" -Feature $f
            }
            return $all
        }
        "jit" {
            $all = @()
            foreach ($f in @("t1", "t2", "diff", "verve")) {
                $all += Get-FeatureSteps -Module "jit" -Feature $f
            }
            return $all
        }
    }

    $entry = $ModuleCatalog[$Module]
    if ($entry.features.Count -eq 0) {
        return Get-FeatureSteps -Module $Module -Feature ""
    }
    $all = @()
    foreach ($f in $entry.features.Keys) {
        $all += Get-FeatureSteps -Module $Module -Feature $f
    }
    return $all
}

function Invoke-Steps {
    param(
        [array]$Steps,
        [string[]]$ExtraArgs,
        [bool]$DryRun
    )
    foreach ($step in $Steps) {
        $cmdArgs = @("test") + $step.CargoArgs
        $tailArgs = @()
        if ($step.TestArgs.Count -gt 0) { $tailArgs += $step.TestArgs }
        if ($ExtraArgs.Count -gt 0) {
            if ($step.HasHarness) {
                $tailArgs += $ExtraArgs
            } else {
                Write-Host "[note] skipping extra test args for harness=false target ($($step.CargoArgs -join ' '))" -ForegroundColor Yellow
            }
        }
        if ($tailArgs.Count -gt 0) {
            $cmdArgs += "--"
            $cmdArgs += $tailArgs
        }

        $envPrefix = ""
        if ($step.EnvVars.Count -gt 0) {
            $pairs = $step.EnvVars.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }
            $envPrefix = ($pairs -join " ") + " "
        }
        $display = "${envPrefix}cargo $($cmdArgs -join ' ')"
        if ($DryRun) {
            Write-Host "[dry-run] $display"
            continue
        }

        Write-Host "==> $display" -ForegroundColor Green
        $savedEnv = @{}
        foreach ($kv in $step.EnvVars.GetEnumerator()) {
            $savedEnv[$kv.Key] = [Environment]::GetEnvironmentVariable($kv.Key, "Process")
            [Environment]::SetEnvironmentVariable($kv.Key, $kv.Value, "Process")
        }
        try {
            & cargo @cmdArgs
            $code = $LASTEXITCODE
        } finally {
            foreach ($kv in $savedEnv.GetEnumerator()) {
                [Environment]::SetEnvironmentVariable($kv.Key, $kv.Value, "Process")
            }
        }
        if ($code -ne 0) { exit $code }
    }
}

function Map-PathToTargets {
    param([string]$RelPath)
    $p = $RelPath -replace '\\', '/'
    switch -Regex ($p) {
        '^crates/verve-http1/'                       { return @("net:http1") }
        '^crates/verve-net/tests/cache\.rs$'         { return @("net:cache") }
        '^crates/verve-net/tests/http2\.rs$'         { return @("net:h2") }
        '^crates/verve-net/'                         { return @("net:cache", "net:h2", "net:transport") }
        '^crates/verve-napi/'                        { return @("napi:") }
        '^crates/verve-asar/'                        { return @("asar:") }
        '^crates/verve-dom/tests/css/matrix\.rs$'    { return @("dom:css-matrix") }
        '^crates/verve-dom/'                         { return @("dom:") }
        '^crates/(verve-layout|taffy)/'                      { return @("layout:") }
        '^crates/verve-browser-components/' { return @("browser:components") }
        '^crates/verve-browser/(src/(app/(tests/)?|ui/)components(\.rs$|/)|tests/rune/components\.rs$)' { return @("browser:components") }
        '^crates/verve-gpui/src/components(\.rs$|/)' { return @("browser:components") }
        '^crates/verve-electron/(src/api|tests/app)/browser_components(\.rs$|/)' { return @("browser:components") }
        '^(crates/verve-electron/|tests/electron/)'  { return @("electron:") }
        '^crates/verve-gpui/'                        { return @("gpui:") }
        '^crates/verve-gpu/'                         { return @("gpu:") }
        '^crates/verve-page/'                        { return @("page:") }
        '^crates/verve-webview/'                     { return @("webview:") }
        '^crates/verve-browser/(src/rune_ui/|tests/rune/|tests/rune\.rs$|tests/fixtures/rune[.-])' { return @("browser:window") }
        '^crates/verve-setup/'                       { return @("browser:setup") }
        '^crates/verve-browser/'                     { return @("browser:") }
        '^crates/boa/core/heap/'                     { return @("boa:heap") }
        '^crates/boa/core/mir/'                      { return @("boa:mir") }
        '^crates/boa/core/masm/'                     { return @("boa:masm") }
        '^crates/boa/core/regex/'                    { return @("boa:regex") }
        '^crates/boa/core/builtins/'                 { return @("boa:builtins") }
        '^crates/boa/core/jit/src/tests/j6_baseline' { return @("boa:jit-t1") }
        '^crates/boa/core/jit/src/tests/j7_opt/([a-z]+)\.rs$' {
            $sub = $Matches[1]
            if ($sub -in $J7Submodules) { return @("boa:jit-t2:$sub") }
            return @("boa:jit-t2")
        }
        '^crates/boa/core/jit/src/tests/j7_opt'      { return @("boa:jit-t2") }
        '^(crates/boa/core/jit/|crates/boa/core/core/src/vm/jit\.rs$|crates/boa/core/jit_abi/)' { return @("boa:jit-t1", "boa:jit-t2") }
        '^crates/boa/'                               { return @("boa:engine") }
        '^crates/verve/(src/crypto|tests/node_io/crypto)'         { return @("node:crypto") }
        '^crates/verve/(src/stream|src/streams\.rs|tests/node_io/stream)' { return @("node:stream") }
        '^crates/verve/(src/fs|tests/fs\.rs)'                     { return @("node:fs") }
        '^crates/verve/(src/child_process|tests/node_io/child_process\.rs|tests/run_as_node\.rs)' { return @("node:child") }
        '^crates/verve/tests/node_io\.rs$'                        { return @("node:crypto", "node:stream", "node:child") }
        '^crates/verve/src/sqlite'                                { return @("node:sqlite") }
        '^crates/verve/(src/network/proxy\.rs|tests/net/proxy\.rs)' { return @("net:proxy") }
        '^crates/verve/(src/fetch|src/browser_net|tests/net/fetch|tests/net/browser_net\.rs)' { return @("net:fetch") }
        '^crates/verve/(src/network/|src/sockets\.rs|src/transport\.rs|tests/net/network\.rs|tests/net/transport\.rs|tests/net\.rs$)' { return @("net:transport") }
        '^crates/verve/(src/modules\.rs|src/cjs_exports\.rs|src/module_hooks\.rs|src/import_map\.rs|src/package_json\.rs|tests/modules_cli/module)' { return @("modules:cjs") }
        '^crates/verve/(src/esm|tests/modules_cli/esm\.rs)'       { return @("modules:esm") }
        '^crates/verve/(src/typescript\.rs|tests/modules_cli/typescript\.rs)' { return @("modules:ts") }
        '^crates/verve/(src/code_cache|tests/modules_cli/code_cache\.rs)' { return @("modules:code-cache") }
        '^crates/verve/(src/npm/|tests/modules_cli/npm/)'         { return @("modules:npm") }
        '^crates/verve/(src/world\.rs|tests/isolation/world)'     { return @("isolation:worlds") }
        '^crates/verve/(src/worker|tests/isolation/worker)'       { return @("isolation:workers") }
        '^crates/verve/(src/vm\.rs|tests/isolation/vm\.rs)'       { return @("isolation:vm") }
        '^crates/verve/(src/isolate\.rs|src/embed\.rs|src/hooks\.rs|src/clone|src/alloc_tag\.rs|src/external_bytes\.rs|tests/isolation/(isolate|embedder_hooks|remote_port)\.rs|tests/isolation\.rs$)' { return @("isolation:embedder") }
        '^crates/verve/(src/dom_events|tests/web/web_events\.rs)' { return @("web:events") }
        '^crates/verve/(src/messaging|tests/web/web_messaging\.rs)' { return @("web:messaging") }
        '^crates/verve/(src/origin\.rs|tests/web/origin\.rs)'     { return @("web:origin") }
        '^crates/verve/(src/indexeddb|tests/web/indexeddb\.rs)'   { return @("web:idb") }
        '^crates/verve/tests/web\.rs$'                            { return @("web:") }
        '^crates/verve/(src/bin/verve\.rs|src/cli|src/js_profile\.rs|tests/modules_cli/(cli|js_profile|rebon)\.rs)' { return @("cli:cli") }
        '^crates/verve/(src/permission\.rs|tests/modules_cli/permission\.rs)' { return @("cli:permission") }
        '^crates/verve/(src/wasm\.rs|tests/modules_cli/wasm\.rs)' { return @("cli:wasm") }
        '^crates/verve/tests/modules_cli\.rs$'                    { return @("modules:", "cli:") }
        '^crates/verve/(tests/jit\.rs$|examples/jit_probe\.rs$)'  { return @("cli:jit") }
        '^crates/verve/(build\.rs$|src/addon\.rs|tests/napi_suite)' { return @("napi:cli") }
        '^crates/verve/'                                          { return @("node:core") }
        default                                      { return @() }
    }
}

function Get-ChangedFiles {
    param([string]$Base)
    $files = [System.Collections.Generic.HashSet[string]]::new([System.StringComparer]::OrdinalIgnoreCase)

    $resolvedBase = $Base
    if ([string]::IsNullOrEmpty($resolvedBase)) {
        foreach ($cand in @("origin/main", "main", "HEAD~1")) {
            & git rev-parse --verify --quiet "$cand^{commit}" 2>$null | Out-Null
            if ($LASTEXITCODE -eq 0) {
                $resolvedBase = $cand
                break
            }
        }
    }

    if (-not [string]::IsNullOrEmpty($resolvedBase)) {
        $diffOut = & git diff --name-only "$resolvedBase...HEAD" 2>$null
        if ($LASTEXITCODE -ne 0) {
            $diffOut = & git diff --name-only "$resolvedBase" 2>$null
        }
        foreach ($line in $diffOut) {
            if (-not [string]::IsNullOrWhiteSpace($line)) { [void]$files.Add($line.Trim()) }
        }
    }

    $statusOut = & git status --porcelain -uall 2>$null
    foreach ($line in $statusOut) {
        if ($line.Length -lt 4) { continue }
        $raw = $line.Substring(3).Trim()
        if ($raw -match '^.+ -> (.+)$') { $raw = $Matches[1] }
        $raw = $raw.Trim('"')
        if (-not [string]::IsNullOrWhiteSpace($raw)) { [void]$files.Add($raw) }
    }

    return [PSCustomObject]@{
        Base  = $resolvedBase
        Files = ($files | Sort-Object)
    }
}

function Invoke-Changed {
    param(
        [string]$Base,
        [bool]$DryRun,
        [string[]]$ExtraArgs
    )
    $res = Get-ChangedFiles -Base $Base
    if ($res.Files.Count -eq 0) {
        Write-Host "No changed files detected (base: $($res.Base)). Nothing to test."
        return
    }

    $wholeMods = [System.Collections.Generic.HashSet[string]]::new()
    $targets = [System.Collections.Generic.List[string]]::new()
    $unmapped = [System.Collections.Generic.List[string]]::new()

    foreach ($f in $res.Files) {
        $mapped = Map-PathToTargets -RelPath $f
        if ($mapped.Count -eq 0) {
            $unmapped.Add($f)
            continue
        }
        foreach ($t in $mapped) {
            $idx = $t.IndexOf(':')
            $m = $t.Substring(0, $idx)
            $feat = $t.Substring($idx + 1)
            if ([string]::IsNullOrEmpty($feat)) {
                [void]$wholeMods.Add($m)
            }
            if (-not $targets.Contains($t)) {
                $targets.Add($t)
            }
        }
    }

    # Prune feature-level targets already covered by a whole-module target (or boa:jit-t2 covering boa:jit-t2:sub).
    $hasAllJ7 = $targets.Contains("boa:jit-t2")
    $finalTargets = [System.Collections.Generic.List[string]]::new()
    foreach ($t in $targets) {
        $idx = $t.IndexOf(':')
        $m = $t.Substring(0, $idx)
        $feat = $t.Substring($idx + 1)
        # The default browser suite does not enable the optional GPUI and Electron hosts.
        if ($t -ne "browser:components" -and -not [string]::IsNullOrEmpty($feat) -and $wholeMods.Contains($m)) { continue }
        if ($hasAllJ7 -and $t -like "boa:jit-t2:*") { continue }
        $finalTargets.Add($t)
    }

    Write-Host "Changed files: $($res.Files.Count) (base: $($res.Base))"
    if ($unmapped.Count -gt 0) {
        Write-Host "Ignored non-test paths ($($unmapped.Count)): $($unmapped -join ', ')"
    }
    if ($finalTargets.Count -eq 0) {
        Write-Host "No test modules affected by current changes."
        return
    }

    $labels = $finalTargets | ForEach-Object { ($_ -replace ':$', '') -replace ':', ' ' }
    Write-Host "Selected targets ($($finalTargets.Count)): $($labels -join ', ')"

    $steps = @()
    foreach ($t in $finalTargets) {
        $idx = $t.IndexOf(':')
        $m = $t.Substring(0, $idx)
        $feat = $t.Substring($idx + 1)
        $steps += Get-ModuleSteps -Module $m -Feature $feat
    }
    Invoke-Steps -Steps $steps -ExtraArgs $ExtraArgs -DryRun $DryRun
}

# --- Argument parsing (handles both `--` and PowerShell-stripped `--` cleanly) ---
$dryRun = $false
$positional = [System.Collections.Generic.List[string]]::new()
$extraArgs = [System.Collections.Generic.List[string]]::new()
$afterDash = $false

foreach ($a in $args) {
    if ($afterDash) {
        $extraArgs.Add([string]$a)
        continue
    }
    if ($a -eq "--") {
        $afterDash = $true
        continue
    }
    if ($a -eq "--dry-run" -or $a -eq "-n") {
        $dryRun = $true
        continue
    }
    if ($a -eq "--help" -or $a -eq "-h" -or $a -eq "help") {
        Show-Usage
        exit 0
    }
    if ($a -like "-*" -or $positional.Count -ge 2) {
        $extraArgs.Add([string]$a)
        continue
    }
    $positional.Add([string]$a)
}

if ($positional.Count -eq 0) {
    Show-Usage
    exit 0
}

$cmd = $positional[0]
$arg2 = if ($positional.Count -ge 2) { $positional[1] } else { "" }

switch ($cmd) {
    "list" {
        Show-List
        exit 0
    }
    "changed" {
        Invoke-Changed -Base $arg2 -DryRun $dryRun -ExtraArgs $extraArgs.ToArray()
        exit 0
    }
    default {
        $steps = Get-ModuleSteps -Module $cmd -Feature $arg2
        Invoke-Steps -Steps $steps -ExtraArgs $extraArgs.ToArray() -DryRun $dryRun
        exit 0
    }
}
