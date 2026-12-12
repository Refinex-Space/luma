# Luma Fjord

![Fjord](./fjord.svg)

The continuous fold and the rounded foot define the Luma mark. The stable palette uses deep blue shadows, a petrol blue face and a pale cyan edge. Keep the silhouette unchanged in development, preview and nightly builds. Their color shifts distinguish channels.

## Assets

- [fjord.svg](./fjord.svg) is the editable, transparent color master. The macOS background and channel colors live in [generate-brand.mjs](../../script/generate-brand.mjs).
- [Desktop resources](../../crates/zed/resources) contain the four macOS ICNS families, the macOS document icon, PNGs for About and Linux, and freestanding Windows ICOs. The update helper uses the stable ICO.
- [Interface icons](../icons) use the 16-unit monochrome paths in `ai_luma.svg` and `luma_*.svg`. The gap inside the fold must remain visible in both themes. Keep the status glyphs distinct at 16 pixels.
- [Welcome and Copilot](../images) use separate theme-tinted vectors. Preserve the original Copilot mark in the co-branded image.

## Rebuild and verify

From the repository root, run the following after editing the color master. The renderer is a development dependency only. Desktop builds use the checked-in files directly.

```sh
npm install --prefix target/luma-brand --no-audit --ignore-scripts @resvg/resvg-js@2.6.2
node script/generate-brand.mjs
node script/generate-brand.mjs --check
node script/check-brand.mjs
cargo test --locked -p icons -p release_channel --lib
```

The standalone brand check requires only Node.js. Inspect the smallest icon sizes, then launch the native bundle and open About Luma. For release signing, use the product's own provisioning profile and `LUMA_MACOS_SIGNING_IDENTITY`. Windows manifests use the development subject `CN=Refinex-Space`. Match the Appx subject to the signing certificate and synchronize its publisher ID in the installer before distribution.
