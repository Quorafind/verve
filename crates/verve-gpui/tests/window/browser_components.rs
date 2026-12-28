//! 真实 Electron 可执行文件、本地页面和独立用户目录。窗口不抢占焦点。

#[test]
#[ignore = "opens a real Electron window"]
fn toggling_components_keeps_the_document_and_adjusts_the_page_viewport() {
    let script = r#"
        const { app, BrowserWindow } = require('electron')
        const delay = ms => new Promise(resolve => setTimeout(resolve, ms))
        app.whenReady().then(async () => {
            const win = new BrowserWindow({
                width: 840, height: 540, frame: false, show: false
            })
            const page = win.webContents
            let changes = 0
            win.on('browser-components-changed', () => changes++)
            await win.loadURL('data:text/html,' + encodeURIComponent(
                '<title>Layout test</title><div style="-webkit-app-region:drag;height:40px">Local</div>'
            ))
            // Windows 即使隐藏标题栏也保留可拉伸边框。等待真实客户区同步，
            // 用未挂载组件的页面视口作基准，不能用构造时的预测外框尺寸。
            const shown = new Promise(resolve => win.once('show', () => resolve()))
            win.showInactive()
            await shown
            const [w, h] = await page.executeJavaScript(
                'window.layoutMarker = 73; [innerWidth, innerHeight]'
            )
            const outer = win.getSize().join('x')
            if (w < 624 || h < 160 || win.getBrowserComponents() !== false)
                throw Error('Invalid unmounted viewport: ' + [w, h])
            async function expectSize(horizontal, vertical) {
                let state
                for (let attempt = 0; attempt < 120; attempt++) {
                    state = await page.executeJavaScript('[innerWidth, innerHeight, window.layoutMarker]')
                    if (win.webContents !== page || state[2] !== 73)
                        throw Error('Layout replaced the page or its document')
                    if (win.getSize().join('x') !== outer)
                        throw Error('Layout resized the native window')
                    if (Math.abs(w - horizontal - state[0]) <= 1 &&
                        Math.abs(h - vertical - state[1]) <= 1) return
                    await delay(25)
                }
                throw Error('Unexpected page size: ' + state + ', baseline: ' + [w, h] +
                    ', outer: ' + outer +
                    ', expected insets: ' + [horizontal, vertical])
            }
            win.setBrowserComponents({ top: ['tabBar'] })
            await expectSize(0, 40)
            win.setBrowserComponents({ left: ['navigation'], leftWidth: 208,
                right: ['tabs'], rightWidth: 216, top: ['tools', 'tabBar'] })
            win.setBrowserTabs([{id: 'one', title: 'Local'}], 'one')
            await expectSize(424, 80)
            win.setBrowserCustomizing(true)
            await delay(120)
            win.setBrowserCustomizing(false)
            win.setBrowserComponentVisible('navigation', false)
            await expectSize(216, 80)
            win.setBrowserComponents(false)
            await expectSize(0, 0)
            if (changes || win.getBrowserComponents() !== false)
                throw Error('The host echoed a JS change')
            app.exit(0)
        }).catch(error => {
            console.error(error)
            app.exit(7)
        })
    "#;
    let output = crate::support::run_window("browser-components", Some(script), &[], &[], 45);
    assert!(
        output.status.success(),
        "Electron {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}
