// The rows of the list: an icon and three spans each. Shared by the page and by the in-process
// benchmarks (`crates/verve-gpui/src/bench.rs`), which run it in a document of their own.
function buildRows(list, count) {
  const html = [];
  for (let i = 0; i < count; i++) {
    const hue = (i * 37) % 360;
    html.push(
      `<div class="row"><i class="icon" style="background:hsl(${hue}, 60%, 55%)"></i>` +
        `<span class="name">Item ${i}</span><span class="kind">kind ${i % 7}</span>` +
        `<span class="size">${(i * 13) % 997} KB</span></div>`,
    );
  }
  list.innerHTML = html.join('');
}
