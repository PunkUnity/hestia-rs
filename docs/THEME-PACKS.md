# Make a Hestia theme pack

## Install a pack

1. Download a starter ZIP or choose a pack someone shared. Keep the ZIP intact. [Theme downloads](THEME-DOWNLOADS.md)
2. In Hestia, open **Settings → Appearance → Theme → Load Theme Pack from File** and select the ZIP.
3. Preview the result and tap **Save** to add it to the theme list and use it on this device. **Back** discards the preview. If you import a new revision with the same pack ID, Save replaces that entry.

To remove themes from your list, open **Settings → Appearance → Theme → Manage themes**, check any built-in or imported themes, and choose **Remove selected**. If the active theme is removed, Hestia selects an available theme. An empty list uses the default appearance. Choose **Restore built-in themes** in the same menu to bring back the built-ins, or load a ZIP again to bring back an imported pack.

**Settings → Loading screen** offers Flame, Pulse, Orbit and Still. Each uses the current theme palette. Frosted Glass adds ice and glints, and Electric sends arcs around the progress bar. With Dark Rainbow, the rings carry color outward in Pulse, the lights change hue as they travel in Orbit, and the Flame colors rise with the embers. Still pauses the artwork and theme effects. Preview any combination in Settings without connecting to a host.

## Make and share a pack

1. Download and extract the Theme Builder. Open `theme-builder.html` in a browser. The builder works offline. [Download Theme Builder](../tools/theme-packs/theme-builder.zip?raw=true)
2. Pick a starting palette, give your theme a name, and edit the colors. Use the swatches or enter hex values. The preview updates as you edit.
3. Select **Download ZIP** and share the file as-is. Use **Open ZIP or JSON** to check an existing pack and keep editing it. Keep the same pack ID when publishing a new version.

Each built-in theme has a starter ZIP with a full palette. Harbor is a sample pack built on Hearth. ZIPs carry palette values, including translucent panels. The corresponding built-in themes draw the ice, voltage, and spectrum effects.

## Edit a manifest directly

Extract `manifest.json`, set a distinct lowercase `id` such as `your-name.seaglass`, and update the name and colors. Use a built-in starter's `base` value. Omitted colors follow the base. Compress `manifest.json` itself so it sits at the root of the ZIP, then open it in the builder to validate and preview.

This example changes the buttons and focus glow.

```json
{
  "format_version": 1,
  "id": "your-name.seaglass",
  "name": "Seaglass",
  "version": "1.0.0",
  "base": "hearth",
  "components": {
    "palette": {
      "accent": "#62e5cd",
      "accent-hover": "#8cf5df",
      "accent-pressed": "#49c9b3",
      "on-accent": "#072622",
      "glow": "#62e5cd66"
    }
  }
}
```

Use `#RRGGBB` for colors. The `surface`, `card`, `card-hover`, `glow`, and `scrim` roles also accept `#RRGGBBAA` for transparency. Check text against its surface, and check accent text against all three accent button states. [Full starter manifest](../tools/theme-packs/harbor/manifest.json)

Hestia accepts ZIPs up to 256 KB containing a single `manifest.json` at the archive root. The file may be stored or deflated. Version 1 packs carry palette data, and the app supplies the visual effects and loading animations.
