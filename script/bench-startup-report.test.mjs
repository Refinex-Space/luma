import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

function sample() {
    const phases = ["preflight", "desktop_initialized", "first_scene", "document_opened",
        "editor_ready", "scan_observed", "index_complete", "settled"];
    const samples = Object.fromEntries(phases.map((phase, index) => [
        phase, { phase, main_ms: index * 10, spawn_ms: index * 10 + 3, rss_bytes: 400, peak_rss_bytes: 420 },
    ]));
    return { group: "native", status: 0, source: "main.rs", files: 2, visible_files: 2, skipped: 0,
        indexed_files: 1, declarations: 3, ok: true, hidden: true, restricted: true, samples,
        window_timing: { requested: 11, scheduled: 12, ready: 13, root: 14, draw_start: 15, draw_end: 19,
            observed: 20, layout_request: 1, prepaint: 1.5, paint: 0.5 } };
}

function compare(change, interaction = false) {
    const directory = mkdtempSync(join(tmpdir(), "startup-test-"));
    try {
        const files = ["before", "after"].map(name => {
            const file = join(directory, name + ".jsonl");
            const rows = [1, 2, 3].map(round => ({ ...sample(), round }));
            if (interaction) {
                for (const row of rows) {
                    row.interaction = {
                        undo: true, unopened_top_result: true, input_draw_ms: 6, lookup_ms: 1, lookup_to_draw_ms: 12,
                        phases_ms: { handle_input: 2, input_frame: 3, input_clear: 1, input_flush: 1, input_check: 1, undo_draw: 1,
                            undo_flush: 1, target_open: 1, syntax: 2, resolve: 1, activate: 1, select: 1, redraw: 2,
                            jump_check: 2, jump_flush: 1 },
                    };
                }
            }
            if (name === "after") change(rows);
            const summary = Object.fromEntries(Object.keys(rows[0].samples).map(phase => [phase, {}]));
            writeFileSync(file, [{ files: 2, sha256: "0".repeat(64), rounds: 3, release: true },
                ...rows, { group: "native_summary", rounds: 3, profile: "release", files: 2, source: "main.rs",
                    summary, settleMs: 10 }].map(row => JSON.stringify(row)).join("\n"));
            return file;
        });
        return spawnSync(process.execPath, [join(import.meta.dirname, "bench-startup-report.mjs"), ...files], { encoding: "utf8" });
    } finally {
        rmSync(directory, { recursive: true, force: true });
    }
}

test("separates queue, window preparation and first draw within each process", () => {
    const result = compare(() => {});
    assert.equal(result.status, 0, result.stderr);
    const { metrics } = JSON.parse(result.stdout);
    assert.equal(metrics.queueMs.current.median, 1);
    assert.equal(metrics.windowConstructionMs.current.median, 1);
    assert.equal(metrics.drawMs.current.median, 4);
    assert.equal(metrics.prepaintMs.current.median, 1.5);
});

for (const [label, change] of [
    ["missing first frame", row => { delete row.window_timing; }],
    ["invalid view order", row => { row.window_timing.root = 12; }],
    ["late observation", row => { row.window_timing.observed = 21; }],
    ["impossible duration", row => { row.window_timing.paint = 10; }],
    ["different declaration counts", row => { row.declarations -= 1; }],
]) {
    test("rejects " + label, () => assert.equal(compare(rows => change(rows[1])).status, 1));
}

test("counts the delivered frame separately from verification and window updates", () => {
    const result = compare(() => {}, true);
    assert.equal(result.status, 0, result.stderr);
    const { metrics } = JSON.parse(result.stdout);
    assert.equal(metrics.handleInputMs.current.median, 2);
    assert.equal(metrics.inputFrameMs.current.median, 3);
    assert.equal(metrics.inputDrawMs.current.median, 6);
    assert.equal(metrics.drawMs.current.median, 4);
    assert.equal(metrics.lookupToFrameMs.current.median, 9);
    assert.equal(metrics.lookupToDrawMs.current.median, 12);
});

for (const [label, mutate] of [
    ["incorrect input duration", trace => { trace.input_draw_ms = 9; }],
    ["incorrect navigation duration", trace => { trace.phases_ms.redraw += 1; }],
    ["negative duration", trace => { trace.phases_ms.undo_draw = -1; }],
    ["incomplete timeline", trace => { delete trace.phases_ms.input_check; }],
    ["unverified navigation", trace => { trace.unopened_top_result = false; }],
    ["inconsistent timing protocols", trace => { delete trace.phases_ms; }],
]) {
    test("rejects " + label, () => assert.equal(compare(rows => mutate(rows[1].interaction), true).status, 1));
}
