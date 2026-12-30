// 沿用 crates/verve/examples/jit_probe.rs 的数值循环和 32 位截断。
function f(n) {
    let s = 0;
    for (let i = 0; i < n; i++) {
        s = (s + i * 3) | 0;
    }
    return s;
}
let t = 0;
for (let k = 0; k < 2000; k++) {
    t = (t + f(1000)) | 0;
}
t;
