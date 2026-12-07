/* global add_completion_callback */
/* global setup */

/*
 * Verve's copy of web-platform-tests' `resources/testharnessreport.js`, installed over the
 * checkout's by `scripts/wpt/run.py`. Upstream's file is a stub vendors replace; this one keeps its
 * `window.opener` settings and adds the report `verve-wpt` reads back: when the harness completes,
 * its status and every subtest's name, status and message, as a JSON string in
 * `window.__verveWptResult`.
 */

try {
    if (window.opener && "testharness_properties" in window.opener) {
        setup(JSON.parse(JSON.stringify(window.opener.testharness_properties)));
    }
} catch (e) {
}

/* No results table in the page: nobody looks at it, and laying it out is most of a big test's time. */
setup({ output: false });

add_completion_callback(function (tests, harness_status) {
    var report = {
        status: harness_status.status,
        message: harness_status.message || null,
        tests: tests.map(function (test) {
            return { name: test.name, status: test.status, message: test.message || null };
        })
    };
    window.__verveWptResult = JSON.stringify(report);
});
