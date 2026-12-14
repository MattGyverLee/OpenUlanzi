# OpenUlanzi tabs

A small browser extension that lets a deck key switch to a tab already showing a website, instead
of opening the site again in a new tab. Browsers don't let other programs see what their
background tabs show, so this runs inside the browser and talks to OpenUlanzi on this computer
only (`ws://127.0.0.1:47823`). It sends nothing anywhere else.

It works in Brave, Chrome, Edge and other Chromium browsers.

## Install

1. Open `brave://extensions` (or `chrome://extensions`, `edge://extensions`).
2. Turn on **Developer mode**.
3. Click **Load unpacked** and pick this `browser-extension` folder.
4. In OpenUlanzi, open **Settings** and turn on **Switch to a tab already showing the website**.
   The section says when the extension is connected, which takes up to 30 seconds after
   OpenUlanzi or the browser starts.

## What counts as the same website

The address must match, apart from `http`/`https`, a leading `www.`, a trailing `/` and any
`#part`. A link that redirects, like `gmail.com` landing on `mail.google.com/mail/u/0/`, never
matches; give the key the address the tab ends up on instead.

End the address with `*` to take any tab on that site past that point. `https://open.spotify.com/*`
switches to whichever Spotify tab is open, on any track or playlist, and opens
`https://open.spotify.com/` when there is none. The star goes where it is written:
`https://github.com/me/repo/*` takes `repo` and `repo/issues`, but not `repo2`. With several
matching tabs, the one used last wins.

When no tab matches, the extension isn't loaded, or the browser isn't running, the website opens
the usual way. A key with **Always open a new tab** ticked skips the check.

The extension only sees the browser profile it is loaded in. Load it in each profile you use.

Private windows are off limits: the extension can't be allowed into them, and it skips private
tabs even so. OpenUlanzi brings the window up by its title, and leaves it alone when a private
window happens to show a page with the same title.

Settings also has **Open websites in**, which picks the browser for website keys. It starts at
**Default browser**.
