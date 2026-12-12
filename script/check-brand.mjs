// Run without installing a renderer. generate-brand.mjs --check also compares pixels.
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync, readdirSync } from "node:fs";

const root = new URL("../", import.meta.url);
const bytes = (path) => readFileSync(new URL(path, root));
const read = (path) => bytes(path).toString("utf8");
const resources = "crates/zed/resources";
const manifest = read("crates/zed/Cargo.toml");
const runtime = read("crates/release_channel/src/lib.rs").split("#[cfg(test)]")[0];
const installer = read("script/bundle-windows.ps1");
const linux = read("script/lib/luma-bundle.sh");
const ids = new Set();
const icons = new Set();

function png(data, size) {
    assert.equal(data.subarray(0, 8).toString("hex"), "89504e470d0a1a0a");
    assert.equal(data.readUInt32BE(16), size);
    assert.equal(data.readUInt32BE(20), size);
    assert.equal(data[25], 6, "Expected an RGBA image");
}

function checkIco(data) {
    const sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256];
    assert.equal(data.readUInt32LE(), 65536);
    assert.equal(data.readUInt16LE(4), sizes.length);
    let offset = 6 + sizes.length * 16;
    for (const [i, size] of sizes.entries()) {
        const entry = 6 + i * 16;
        assert.equal(data[entry] || 256, size);
        assert.equal(data[entry + 1] || 256, size);
        assert.equal(data.readUInt32LE(entry + 12), offset);
        const end = offset + data.readUInt32LE(entry + 8);
        png(data.subarray(offset, end), size);
        offset = end;
    }
    assert.equal(offset, data.length);
}

function publisherId(subject) {
    const digest = createHash("sha256").update(subject, "utf16le").digest().readBigUInt64BE();
    const bits = digest.toString(2).padStart(64, "0") + "0";
    return bits.match(/.{5}/g).map(part =>
        "0123456789abcdefghjkmnpqrstvwxyz"[Number.parseInt(part, 2)]).join("");
}

for (const edition of ["", "Dev", "Preview", "Nightly"]) {
    const channel = edition.toLowerCase() || "stable";
    const suffix = edition && "-" + edition;
    const name = edition ? "Luma " + edition : "Luma";
    const appId = "com.refinex.luma" + suffix;
    const userId = "Refinex.Luma" + (edition && "." + edition);
    const metadata = manifest.split(`[package.metadata.bundle-${channel}]`)[1].split("\n[")[0];
    const appx = read(`crates/explorer_command_injector/AppxManifest${suffix}.xml`);
    const identity = appx.match(/<Identity\s+Name="([^"]+)"\s+Publisher="([^"]+)"/);
    assert.equal(identity[1], userId);
    assert.ok(installer.includes("__" + publisherId(identity[2])), "Appx publisher mismatch");
    assert.ok(appx.includes(`<DisplayName>${name}</DisplayName>`));
    assert.ok(installer.includes(`$appUserId = "${userId}"`));
    assert.ok(installer.includes(`$appMutex = "Luma-Editor-${edition || "Stable"}-Instance-Mutex"`));
    assert.ok(linux.includes("APP_ID=" + appId));
    for (const text of [name, appId, userId]) assert.ok(runtime.includes(`"${text}"`), text);
    assert.ok(metadata.includes(`identifier = "${appId}"`));
    assert.ok(metadata.includes(`name = "${name}"`));
    assert.ok(metadata.includes('osx_url_schemes = ["luma"]'));
    const file = "app-icon" + suffix.toLowerCase();
    assert.ok(metadata.includes(`"resources/${file}.icns"`));
    checkIcns(bytes(`${resources}/${file}.icns`));
    for (const size of [512, 1024]) {
        const path = `resources/${file}${size === 512 ? "" : "@2x"}.png`;
        png(bytes("crates/zed/" + path), size);
    }
    const icon = bytes(`${resources}/windows/${file}.ico`);
    checkIco(icon);
    if (!edition) assert.deepEqual(icon, bytes("crates/auto_update_helper/app-icon.ico"));
    icons.add(createHash("sha256").update(icon).digest("hex"));
    ids.add(appx.match(/<desktop5:Verb [^>]*Clsid="([^"]+)"/)[1]);
}
assert.equal(ids.size, 4, "Explorer COM classes must not overlap");
assert.equal(icons.size, 4);
for (const path of ["assets/icons/", "assets/images/"]) {
    const files = readdirSync(new URL(path, root));
    assert.ok(!files.some(file => /^(zed_.*|ai_zed)\.svg$/.test(file)), path);
    assert.equal(files.filter(file => /^(luma_.*|ai_luma)\.svg$/.test(file)).length,
        path === "assets/icons/" ? 11 : 2);
}
function checkIcns(data) {
    assert.equal(data.subarray(0, 4).toString(), "icns");
    assert.equal(data.readUInt32BE(4), data.length);
    const sizes = new Map(Object.entries({
        icp4: 16, icp5: 32, icp6: 64, ic07: 128, ic08: 256, ic09: 512,
        ic10: 1024, ic11: 32, ic12: 64, ic13: 256, ic14: 512,
    }));
    let start = 8;
    while (start < data.length) {
        const type = data.toString("ascii", start, start + 4);
        const end = start + data.readUInt32BE(start + 4);
        assert.ok(end > start + 8 && end <= data.length);
        png(data.subarray(start + 8, end), sizes.get(type));
        sizes.delete(type);
        start = end;
    }
    assert.equal(sizes.size, 0);
}
checkIcns(bytes(resources + "/Document.icns"));
png(bytes("docs/theme/favicon.png"), 64);
console.log("Luma: 4 channel identities, 8 PNGs, 5 ICNS families, 40 ICO frames, helper, document, favicon and SVG inventory verified.");
