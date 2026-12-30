// 缩减自 scripts/js-bench/frontend.js 的 componentProps。
// 逐项创建并立即读取，用对象模拟类名长度，省去数组、字符串和回调。
function createItem(props) {
    return {
        key: props.key, id: props.row.id, ref: props.ref,
        className: props.className, style: props.style
    };
}

const style = { width: 4 };
const label = { length: 2 };
let checksum = 0;
for (let pass = 0; pass < 48; pass++) {
    for (let id = 0; id < 256; id++) {
        const row = { id: id };
        const item = ((row.id + pass) & 7) === 0
            ? createItem({ key: row.id, row: row, ref: row, className: label, style: style })
            : createItem({ key: row.id, row: row });
        checksum += item.key + item.id;
        if (item.ref) checksum++;
        if (item.className) checksum += item.className.length;
        if (item.style) checksum += item.style.width;
    }
}
checksum;
