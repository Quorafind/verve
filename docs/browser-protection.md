# Website protection and local rule packs

Open **Settings → Protection** to turn **Block ads** and **Block trackers** on or off
independently. Both are on by default. They block third-party requests to ad and
analytics services on Verve's built-in lists.

If a page looks broken, select **Pause** to suspend all blocking for the current
host, then reload the page. Select **Resume** to restore protection. Pausing
`www.example.org` leaves `shop.example.org` protected.

## Import and manage rule packs

Use **Settings → Extensions → Import…** to try the [sample rule pack](browser-protection-example.json).
Verve saves a separate copy. Enable the pack to apply it to new requests.
Disabling it keeps the rules. **Remove** deletes only the current profile's copy.
To update a pack, remove the old copy and import the new one.

A rule pack cannot run code, read pages, inject scripts or fetch updates.
To load a compatible Chrome Manifest V2 or V3 extension, pass its folder, ZIP or
CRX file to [`--load-extension`](browser-start.md#extensions) at startup.

Spaces in the same profile share protection settings, rules and session counters.
Counters store no request URLs. Verve counts each blocked request at most once,
attributing it to ads first, then trackers, then plugins. It checks preconnect
hints separately and excludes them from the counts.

If you change the profile storage location, Verve reads and writes `protection.json`
in the profile directory at the new location. Changes in an in-memory window
last only for that session.

## JSON rules

Use a UTF-8 file with version `1`, a name and at least one rule. This example
blocks only third-party script and XHR requests to `metrics.example.org` and
its subdomains when the path starts with `/collect/`.

```json
{
  "version": 1,
  "name": "Metrics",
  "rules": [
    {
      "domain": "metrics.example.org",
      "path_prefix": "/collect/",
      "types": ["script", "xhr"],
      "third_party": true
    }
  ]
}
```

- **`domain`** is required. Use a dotted DNS hostname or IPv4 address without a
  scheme or port. Encode internationalized names as ASCII Punycode.
- **`path_prefix`** is optional and case-sensitive. Start with `/` and use up to
  256 printable ASCII bytes. Percent-encode spaces and non-ASCII characters.
  Matching excludes the query string and fragment.
- **`types`** matches all subresources if omitted or empty. Supported values are
  `subFrame`, `stylesheet`, `script`, `image`, `font`, `object`, `xhr`, `ping`,
  `cspReport`, `media`, `webSocket` and `other`. The engine assigns the type when
  it makes the request.
- **`third_party`** defaults to `false`, matching both first- and third-party
  requests. With `true`, Verve uses its bundled public suffix rules to compare
  the destination's registrable domain with the top-level site's. If the
  top-level site does not use HTTP(S), external network requests count as third-party.
- **`allow`** defaults to `false`. Set it to `true` to override matching blocks
  in the same pack, regardless of rule order. Built-in rules and other packs
  can still block the request.

Verve always allows top-level navigation. Rules apply to HTTP(S) and WebSocket
requests that pass through the browser filter. They cannot remove ads embedded
in the page content or hide empty placeholders. Use Boosts to hide page elements.

## Text lists

Use one entry per line. Verve accepts bare domains, local blocking entries in
hosts file format and Adblock Plus rules that block or allow entire domains.
It ignores blank lines and comments starting with `!` or `#`. The filename
becomes the pack name. Text rules match both first- and third-party requests.

```text
! Sample list
analytics.example.org
0.0.0.0 ads.example.org
127.0.0.1 beacon.example.org
||widgets.example.org^
@@||static.widgets.example.org^
```

Only the forms shown above are supported. Invalid domains, wildcards, extra
options, element-hiding rules or scripts cause the entire import to fail.
Verve reports the problem and also rejects unknown fields in JSON packs.

## Limits and performance

| Scope | Limits |
| --- | --- |
| Imported file | 4 MiB and 65,536 rules |
| Profile | 30 packs, 120,000 rules in total and 4,096 paused hosts |
| Pack name | 1–80 characters, no control characters. Duplicate checks ignore ASCII case. |
| Configuration file | 24 MiB |

On import or update, Verve validates the full configuration, builds a domain
hash table and a compressed path prefix trie, then swaps in the new index
atomically. Each lookup checks the destination domain at label boundaries and
combines pack results with bitmasks. It reads no files, runs no regular
expressions and avoids scanning each rule. With all blocking off, the filter
returns immediately.

To measure the filter alone, run this microbenchmark from the repository root.

```powershell
cargo test -p verve-browser --release --lib protection::tests::profile_filter_hot_path -- --ignored --nocapture
```

The benchmark uses pre-parsed URLs. It reports median and 90th-percentile time
per lookup across repeated measurements for each group, plus parse and compile
times for 50,000 domain rules and 10,000 path rules on a single domain.
