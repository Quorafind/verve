# Verve Browser workspaces

[简体中文使用指南](browser-workspaces.zh-CN.md)

On macOS, use **Cmd** for most shortcuts. Use **Ctrl+Tab** to switch tabs.
**⌘H** hides the browser as in other Mac apps, so press **⌘Y** for history.
Use **⌘[** and **⌘]** to go back and forward, and **⌘⌥←/→** to switch spaces.
The menu bar lists the main commands with their shortcuts.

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

## Find in page

Press **Ctrl+F** to search the current page. Matches are highlighted and counted
as you type. **Enter** goes to the next match, **Shift+Enter** to the previous one,
and **Esc** closes the bar. Text typed into form fields is not searched.

## Page zoom

Press **Ctrl+=** or **Ctrl+-** to change the size of the page and **Ctrl+0** to
return to 100%. On Windows and Linux, holding **Ctrl** and turning the mouse wheel
does the same. The level applies to the whole site in this profile and is
remembered. It appears next to the address when it is not 100%.

## Settings and experiments

Press **Ctrl+,** or choose **Library → Settings** at the bottom left of the sidebar.
The shortcut returns to the last settings section open in this space and
profile. **Ctrl+T** also opens the following addresses. Enter them with
**Ctrl+L** to navigate the current tab and use **Alt+←/→** for history.

| Address | Controls |
| --- | --- |
| `verve://settings` | Search engine (DuckDuckGo, Google or Bing), appearance, website language, downloads, auto-archive, two Peek gestures and website motion |
| `verve://settings/protection` | Site protection. Open from a website's shield to pause or resume protection for its host |
| `verve://settings/extensions` | Local rule packs for the current profile |
| `verve://settings/storage` | Folders, history and site data |
| `verve://flag` | Experiments in their own tab. Also available via `verve://flags` or `>flags` in the command bar |

Settings and Experiments can sit side by side in split view. Click within
a page and use **←/→** to change sections, **↑/↓** or **Tab/Shift+Tab** to
move between controls and **Enter** or **Space** to apply. **Ctrl+W** or **Ctrl+F4**
closes an unpinned settings tab and returns to its opener if still in scope. Internal
pages stay out of browsing history.

On macOS, **Default browser** shows which browser opens links from other apps. **Use Verve…** asks
the system to change it, and the system asks you to confirm. It appears only when Verve runs as an
app, not as a bare executable.

**Appearance** sets the browser, and websites that support it, to light or dark. **System**
follows the system, and open pages change with it.

**Website language** decides which language sites answer in. **System** follows the
order of the languages in your system settings, **English** always asks for English.
Reload pages that are already open to update them.

Experiments start off. Changes take effect immediately in this workspace.
**Reset all** turns off only the experiments. Changes made in an in-memory
window last until the window closes.
Search for an experiment by name in the command bar, for example
`>recent tab switcher`. Press **Enter** once to focus the switch and again to change it.

- **Compact Favorites** shows four icons per row instead of three. Hover for the full title.
- **Recent tab switcher** lets you hold **Ctrl** and cycle in recency order
  with **Tab/Shift+Tab**. Release **Ctrl** to switch or press **Esc** to cancel.
  With this off, the shortcut follows sidebar order.
- **Reveal sidebar on hover** temporarily overlays the hidden sidebar when
  the pointer rests at the left edge. Move away to hide it without resizing the page.

## Sidebar and spaces

Press **Ctrl+S** to toggle the sidebar. At the bottom left, **Library** opens
history, snapshots, archived tabs, spaces, profiles and settings. Use the
**+** at the bottom right to create a space, folder, split or tab.

- **Favorites** (**Ctrl+Shift+D**) share titles and URLs across all spaces.
  Each profile opens its own copy. Double-click to return to the saved URL.
  Right-click an open Favorite to rename it. When Favorites is empty, the
  tiles below the address bar let you view history, browse snapshots or add
  the current page. Moving a Favorite into a folder removes its shared
  shortcut from all spaces.
- **Pinned** (**Ctrl+D**) keeps project tabs under the space name. Drag a tab
  onto the space name to pin it outside folders, or onto a folder to file it.
  Double-click a pinned title to rename it. Click the return
  icon to revisit the pinned URL after navigating away. The tab menu offers
  **Replace pinned URL** and **Reset tab name**.
- **Today** starts below **New Tab**. Drag a tab onto that row to unpin it.
  Background tabs archive after 24 hours away. Use the archive icon next to
  **New Tab** to choose 12 hours, 24 hours, 7 days, 30 days or Never. Visible tabs,
  playing media and detected edits prevent archiving. **Ctrl+Shift+T** lets
  you reopen an archived address from this profile in the current space.
  **Ctrl+W** or **Ctrl+F4** closes a Today tab and leaves fixed entries intact.
  Holding the shortcut down closes only one tab.

### Folders

Choose **+ → New Folder** or click the folder icon beside the space name.
To create a folder and file a tab in one step, right-click the tab and choose
**Move to folder → New folder**. Click a folder to collapse it. The active
tab or split and its folder path stay visible, including during Peek.

Right-click a folder to rename it, **Pin current tab here**, or create a
**New subfolder**. Folders can be four levels deep, including the top level.
**Move folder to…** moves the entire branch within this space. Choose
**Move to root** to bring it back to the top level.

### Spaces, profiles and themes

Choose **+ → New Space** to start with a fresh profile. Switch spaces with
the icons along the bottom, **Ctrl+Shift+←/→** or a horizontal trackpad swipe.
Click the space name for the full list and **Rename space**.

Keep distinct profiles for separate sign-ins. Choose **Library → Profiles** to
reuse an account. Spaces sharing a profile share cookies, local storage,
history, Boosts and protection rules. Switching profiles changes which tabs
appear. Switch back to recover the previous set.

Click the palette beside the space name to preview one of six colors.
Adjust **Intensity** and **Grain** for the frosted background. **Reset**
previews the default theme. Click **Done** or press **Enter** to save it
for this space, or press **Esc** to discard the preview.

## Split view and previews

Each space remembers one horizontal split of two to four pages. Drag a tab
from the sidebar onto the page to the right. Hover over the left or right
half of the page and release when that side lights up. If several pages are
already open side by side, aim for the left or right half of a specific pane.
The new page opens immediately beside that pane on the highlighted side.
The highlight switches sides as soon as the pointer crosses the center of
the pane. The pages stay in place until you release the tab. Only the target
pane splits in half unless it needs extra room from its neighbors.

You can also choose **+ → Split View** to select an open tab or
**+ → New Split Pane** (**Ctrl+Shift+=**) to add a new one. Within the
sidebar, drop onto the middle of another tab's left or right edge to split.
The top and bottom edges of an ordinary row reorder tabs.

By default, pages have no separate title bars in split view. Manage the
group from a single sidebar row. Its equal sections follow the panes from
left to right without number badges. Click a section to focus that page.
Drag it onto the left or right half of another section to reorder panes.
Narrow sections shorten the middle of a title or show only its icon.
Hover for the title. Favorites stay available at the top.
Selecting a tab outside the group leaves the split intact. Click any section
to return. Starting a new split from outside the group replaces the previous
layout and keeps those tabs open.

Drag a page divider for a clipped preview, then release to reflow or press
**Esc** to cancel. Double-click for equal widths. Right-click a page's section
in the sidebar and choose **Remove from split** to take out that page or
**Exit split view** to separate the group. Both keep the tabs open.

**Peek** previews Shift-clicked HTTP(S) links and links to other origins
from pinned tabs and Favorites. Press **Esc** to dismiss or **Ctrl+O** or
**Ctrl+Shift+Enter** to keep the page in Today. **Open in split** places the
existing preview to the right of the source page and preserves its state.

**Ctrl+Shift+N** opens **Little Verve**. **Open in Verve** reloads the URL
in the main window under the original profile. To open external links here,
configure the sending app to run `verve-browser --external "https://example.org/"`
with one HTTP(S) URL. System defaults stay unchanged. On macOS you can also
choose **Verve Browser** as the default web browser in System Settings.

## Downloads

Links marked for download, attachments and files the browser cannot show are
saved to your downloads folder while the page stays open. Press **Ctrl+J** or
click the download button, which appears next to the page tools once there is
something to list. Select a file to pause, resume, open or find it on disk.

Go to **Settings** to change **Downloads folder** or turn on **Ask where to
save each file**. A file never replaces an existing one of the same name.

A page can start one download without a click. Any further ones wait for your
approval in the list. So does a file that a secure page would fetch over an
insecure connection.

Each profile keeps its list for the next time you open the browser. A download
that was still running is then paused, ready to resume, if the server can
continue it safely. Otherwise its unfinished file is removed when you quit and
you can start it again from the list.

## Boosts

Press **Ctrl+Shift+B** on a loaded HTTP(S) page to adjust colors, fonts,
size or CSS. Changes preview on the page right away. Choose **Save Boost**
to keep them.

- **Style** lets you click one element and change its text and background
  colors, font size, spacing, corners and more. Pick **Only this one** or
  **All … like it**, or edit the selector yourself. Leave a value empty to
  keep the site's own. You can also right-click an element and choose
  **Edit Element Style**.
- **Eraser** hides the element you click. **Undo hide** brings the last one back.
- **Elements** lists every styled and hidden element so you can edit, show
  or remove each one.

Press **Esc** to stop picking. Site changes can invalidate saved selectors.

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
and preserves earlier visits and manual snapshots.

On Windows and macOS, turn on **Keep site data** for a profile to stay signed in
between launches. Verve encrypts its persistent cookies and HTTP(S) local storage
with your Windows account, or with a key kept in your macOS Keychain. The switch
applies at once, and turning it off deletes the saved copy. Session cookies stay
temporary. Workspace files, scripts, history and snapshots are not encrypted.

After an update, macOS may ask whether Verve can use its Keychain key. If you
deny access, the profile uses memory only until the next launch. If the key is
lost, choose **Clear site data** to start again.

Press **Ctrl+Shift+Delete**, or **⇧⌘⌫** on macOS, to open the same page and clear
data. Each row asks for confirmation:

| Row | What it deletes |
| --- | --- |
| Clear site data | Cookies and local storage of this profile, in memory and on disk |
| Clear browsing history | Recorded visits of this profile. Manual snapshots stay |
| Clear web cache | Downloaded page files and compiled scripts of all profiles |

The default folder is `Verve/Browser` under Windows `%LOCALAPPDATA%`, macOS
`~/Library/Application Support` or Linux `$XDG_DATA_HOME` (usually
`~/.local/share`). Changing folders requires a restart. Existing files stay
in place. Use `--in-memory` to skip workspace saves, history, snapshots and
disk web caches.

For a reproducible startup trace and a headless screenshot, see
[Measuring page startup](browser-performance.md).
