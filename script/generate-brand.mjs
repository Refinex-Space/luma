// Install the renderer only when rebuilding the checked-in artwork:
// npm install --prefix target/luma-brand --no-audit --ignore-scripts @resvg/resvg-js@2.6.2
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { Resvg } from "../target/luma-brand/node_modules/@resvg/resvg-js/index.js";

const root = new URL("../", import.meta.url);
const master = readFileSync(new URL("assets/brand/fjord.svg", root), "utf8");
const art = master.slice(master.indexOf("<defs>"), master.indexOf("</svg>"));
const resources = "crates/zed/resources";
const check = process.argv.includes("--check");
function output(path, bytes) {
    const destination = fileURLToPath(new URL(path, root));
    if (check) {
        if (!readFileSync(destination).equals(bytes)) throw new Error("Stale asset " + path);
    } else {
        writeFileSync(destination, bytes);
    }
}

function render(content, size) {
    const svg = `<svg xmlns="http://www.w3.org/2000/svg" width="512" height="512" viewBox="0 0 512 512">${content}</svg>`;
    return new Resvg(svg, { fitTo: { mode: "width", value: size } }).render().asPng();
}

const tile = `
<defs>
  <linearGradient id="ceramic" x2=".15" y2="1">
    <stop stop-color="#fff"/><stop offset=".55" stop-color="#fbfbfc"/><stop offset="1" stop-color="#f0f2f5"/>
  </linearGradient>
  <filter id="shadow" x="-30%" y="-30%" width="160%" height="170%">
    <feGaussianBlur stdDeviation="8"/>
  </filter>
  <path id="plate" d="M198 50H314C366 50 393 50 419 65Q444 80 454 110C462 134 462 159 462 198V314C462 366 462 393 447 419Q432 444 402 454C378 462 353 462 314 462H198C146 462 119 462 93 447Q68 432 58 402C50 378 50 353 50 314V198C50 146 50 119 65 93Q80 68 110 58C134 50 159 50 198 50Z"/>
</defs>
<use href="#plate" fill="#142231" opacity=".23" transform="translate(0 9)" filter="url(#shadow)"/>
<use href="#plate" fill="url(#ceramic)" stroke="#dee2e7" stroke-width="1"/>
<ellipse cx="245" cy="414" rx="122" ry="10" fill="#0a3140" opacity=".16" filter="url(#shadow)"/>`;

function ico(mark) {
    const sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256];
    const directory = Buffer.alloc(6 + 16 * sizes.length);
    directory.writeUInt16LE(1, 2);
    directory.writeUInt16LE(sizes.length, 4);
    let offset = directory.length;
    const frames = sizes.map((size, i) => {
        const png = render(`<g transform="translate(-41 -27) scale(1.16)">${mark}</g>`, size);
        const entry = 6 + i * 16;
        directory[entry] = directory[entry + 1] = size % 256;
        directory.writeUInt16LE(1, entry + 4);
        directory.writeUInt16LE(32, entry + 6);
        directory.writeUInt32LE(png.length, entry + 8);
        directory.writeUInt32LE(offset, entry + 12);
        offset += png.length;
        return png;
    });
    return Buffer.concat([directory, ...frames]);
}

function chunk(type, data) {
    const header = Buffer.alloc(8);
    header.write(type, 0, 4, "ascii");
    header.writeUInt32BE(8 + data.length, 4);
    return Buffer.concat([header, data]);
}

function icns(content, frames = new Map()) {
    const types = { icp4: 16, icp5: 32, icp6: 64, ic07: 128, ic08: 256, ic09: 512,
                    ic10: 1024, ic11: 32, ic12: 64, ic13: 256, ic14: 512 };
    return chunk("icns", Buffer.concat(Object.entries(types).map(([type, size]) => {
        if (!frames.has(size)) frames.set(size, render(content, size));
        return chunk(type, frames.get(size));
    })));
}

const paper = `
<path d="M104 26H323L431 134V462Q431 486 407 486H104Q80 486 80 462V50Q80 26 104 26Z"
 fill="#fafbfc" stroke="#aab4c0" stroke-width="5"/>
<path d="M323 26V113Q323 134 344 134H431" fill="#dae2ea" stroke="#aab4c0" stroke-width="5"/>
<g transform="translate(107 141) scale(.58)">${art}</g>`;
output(resources + "/Document.icns", icns(paper));
output("docs/theme/favicon.png", render(`<g transform="translate(-41 -27) scale(1.16)">${art}</g>`, 64));

// Use the same curves in every channel. Tint the two faces together so a
// freestanding Windows icon and its macOS counterpart stay identifiable.
const variants = {
    "": [],
    "-dev": ["#087996", "#20a7af", "#5bd5d1", "#88e8de", "#0b858e", "#34b5bb"],
    "-nightly": ["#243671", "#39538b", "#6589c7", "#89b8ef", "#334583", "#577bbd"],
    "-preview": ["#165293", "#2974bd", "#509ae4", "#79c8fa", "#185da6", "#308ccd"],
};
const colors = ["#0a718f", "#2296b2", "#52bdd5", "#77d8e8", "#096989", "#36a8c3"];
for (const [suffix, palette] of Object.entries(variants)) {
    const symbol = palette.reduce((svg, color, i) => svg.replaceAll(colors[i], color), art);
    const app = tile + `<g transform="translate(39 49) scale(.846)">${symbol}</g>`;
    const frames = new Map();
    output(`${resources}/app-icon${suffix}.icns`, icns(app, frames));
    for (const size of [512, 1024]) {
        output(`${resources}/app-icon${suffix}${size === 512 ? "" : "@2x"}.png`, frames.get(size));
    }
    const windows = ico(symbol);
    output(`${resources}/windows/app-icon${suffix}.ico`, windows);
    if (!suffix) output("crates/auto_update_helper/app-icon.ico", windows);
}
