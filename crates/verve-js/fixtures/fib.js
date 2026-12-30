// 取自 scripts/js-bench/bench.js，缩小递归输入。
function fib(n) {
    return n < 2 ? n : fib(n - 1) + fib(n - 2);
}
fib(20);
