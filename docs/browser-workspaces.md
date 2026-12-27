# Verve Browser workspaces

[简体中文使用指南](browser-workspaces.zh-CN.md)

On macOS, use **Cmd** for most shortcuts. Use **Ctrl+Tab** to switch tabs.

## Command bar

Press **Ctrl+T** and enter a URL or search term. **Ctrl+L** or **Alt+D** edits
the current address. **Ctrl+Shift+C** copies the URL without embedded sign-in
details. For fuzzy matches, try `@mail` for tabs and Favorites in
this profile, `#work` for spaces or `>split` for commands. Select with
**↑/↓** or **Tab/Shift+Tab**, confirm with **Enter** or cancel with **Esc**.

Use **Ctrl+T** and search `>motion` for **Reduce motion on websites** or
**Allow motion on websites**. This workspace preference applies to all
profiles at the next page load. Reload a tab when ready. The command leaves
current forms untouched. Sites choose how to respond to the standard
`prefers-reduced-motion` media query. The initial setting is no preference.

## Settings and experiments

Press **Ctrl+,** or click the Settings icon at the bottom of the sidebar.
The shortcut returns to the last settings section open in this space and
profile. **Ctrl+T** also opens the following addresses. Enter them with
**Ctrl+L** to navigate the current tab and use **Alt+←/→** for history.

| Address | Controls |
| --- | --- |
| `verve://settings` | Search engine (DuckDuckGo, Google or Bing), auto-archive, two Peek gestures and website motion |
| `verve://settings/protection` | Site protection. Open from a website's shield to pause or resume protection for its host |
| `verve://settings/extensions` | Local rule packs for the current profile |
| `verve://settings/storage` | Folders, history and site data |
| `verve://flag` | Experiments in their own tab. Also available via `verve://flags` or `>flags` in the command bar |

Settings and Experiments can sit side by side in split view. Click within
a page and use **←/→** to change sections, **↑/↓** or **Tab/Shift+Tab** to
move between controls and **Enter** or **Space** to apply. **Ctrl+W** or **Ctrl+F4**
closes an unpinned settings tab and returns to its opener if still in scope. Internal
pages stay out of browsing history.

Experiments start off. Changes take effect immediately in this workspace.
**Reset all** turns off only the experiments. Changes made in an in-memory
window last until the window closes.
Search for an experiment by name in the command bar, for example
`>recent tab switcher`. Press **Enter** once to focus the switch and again to change it.

- **Compact Favorites** shows four icons per row. Hover for the full title.
- **Recent tab switcher** lets you hold **Ctrl** and cycle in recency order
  with **Tab/Shift+Tab**. Release **Ctrl** to switch or press **Esc** to cancel.
  With this off, the shortcut follows sidebar order.
- **Reveal sidebar on hover** temporarily overlays the hidden sidebar when
  the pointer rests at the left edge. Move away to hide it without resizing the page.

## Sidebar and spaces

Press **Ctrl+S** to toggle the sidebar. Drag tabs onto section headings to
move them.

- **Favorites** (**Ctrl+Shift+D**) share titles and URLs across all spaces.
  Each profile opens its own copy. Double-click to return to the saved URL.
  Right-click an open Favorite to rename it.
- **Pinned** (**Ctrl+D**) keeps project tabs in this space. Right-click a
  tab and choose **Move to folder → New folder**. Drop tabs onto a folder,
  click to collapse or right-click to rename. A collapsed folder still shows
  the active tab. Double-click a pinned title to rename it. Click the return
  icon to revisit the pinned URL after navigating away. The tab menu offers
  **Replace pinned URL** and **Reset tab name**.
- **Today** archives background tabs after 24 hours away. Click the interval
  to choose 12 hours, 24 hours, 7 days, 30 days or Never for the workspace. Visible tabs,
  playing media and detected edits prevent archiving. **Ctrl+Shift+T** lets
  you reopen an archived address from this profile in the current space.
  **Ctrl+W** or **Ctrl+F4** closes a Today tab and leaves fixed entries intact.
  Holding the shortcut down closes only one tab.

Click **+** below the sidebar tabs to create a space with a fresh profile.
Click its name to rename or recolor it. Switch with **Ctrl+Shift+←/→**, a
horizontal trackpad swipe or the colored dots.

Keep distinct profiles for separate sign-ins. Click the profile name to
reuse an account. Spaces sharing a profile share cookies, local storage,
history, Boosts and protection rules. Switching profiles changes which tabs
appear. Switch back to recover the previous set.

## Split view and previews

Drag another tab onto the highlighted half of a page to compare up to four
pages. In the sidebar, drag to the middle of another tab's left or right
edge and release when the split icon appears. Top and bottom drops still
reorder tabs. **Ctrl+Shift+=** adds a new pane. Drag a divider for a clipped
preview, then release to reflow or press **Esc** to cancel. Double-click for
equal widths. **Exit split view** keeps
the tabs open.

**Peek** previews Shift-clicked HTTP(S) links and links to other origins
from pinned tabs and Favorites. Press **Esc** to dismiss or **Ctrl+O** or
**Ctrl+Shift+Enter** to keep the page in Today. **Open in split** places the
existing preview to the right of the source page and preserves its state.

**Ctrl+Shift+N** opens **Little Verve**. **Open in Verve** reloads the URL
in the main window under the original profile. To open external links here,
configure the sending app to run `verve-browser --external "https://example.org/"`
with one HTTP(S) URL. System defaults stay unchanged.

## Boosts

Press **Ctrl+Shift+B** on a loaded HTTP(S) page to adjust colors, fonts,
size or CSS. Choose **Eraser**, click a body element and select **Save Boost**.
Site changes can invalidate saved selectors.

Boosts apply per profile and origin (scheme, host and port). JavaScript
requires **Run on page load** and **Trust & run**. Approve only trusted code.
It can read page data and act as you. After disabling it, save and reload.
See [Site protection](browser-protection.md) for request blocking.

## History, snapshots and privacy

**Ctrl+H** searches this profile's HTTP(S) visits, including repeats, reloads,
same-page URL changes and visits from Peek or Little Verve. **Ctrl+Shift+S**
saves the focused viewport as a PNG with metadata and element coordinates.
Use **Ctrl+Shift+H** to view snapshots offline. See
[Browser automation](browser-automation.md) for element export and clicks.

Press **Ctrl+,** and select **Storage**. Pausing history affects all profiles
and preserves earlier visits and manual snapshots. On Windows, enable
**Keep site data** per profile and restart to save persistent cookies and
HTTP(S) local storage under Windows account protection. Session data remains
temporary. Workspace files, scripts, history and snapshots lack this protection.

The default folder is `Verve/Browser` under Windows `%LOCALAPPDATA%`, macOS
`~/Library/Application Support` or Linux `$XDG_DATA_HOME` (usually
`~/.local/share`). Changing folders requires a restart. Existing files stay
in place. Use `--in-memory` to skip workspace saves, history, snapshots and
disk web caches.

For a reproducible startup trace and a headless screenshot, see
[Measuring page startup](browser-performance.md).
