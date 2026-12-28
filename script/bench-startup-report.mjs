#!/usr/bin/env node
// node script/bench-startup-report.mjs before.jsonl after.jsonl
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

const phases = ["preflight", "desktop_initialized", "first_scene", "document_opened",
    "editor_ready", "scan_observed", "index_complete", "settled"];

function load(file) {
    const [input, ...runs] = readFileSync(file, "utf8").trim().split("\n").map(JSON.parse);
    const { group, summary, ...environment } = runs.pop();
    assert.equal(group, "native_summary");
    assert.equal(environment.profile, "release");
    assert.equal(input.release, true);
    assert.match(input.sha256, /^[0-9a-f]{64}$/);
    assert.equal(environment.files, input.files);
    assert.equal(runs.length, input.rounds);
    assert.equal(runs.length, environment.rounds);
    assert(runs.length >= 1 && Object.keys(summary).length >= phases.length);
    const { indexed_files, declarations } = runs[0];
    const series = {};
    const collect = (key, value) => {
        assert(Number.isFinite(value) && value >= 0, key);
        (series[key] ??= []).push(value);
    };
    for (const [index, row] of runs.entries()) {
        assert.equal(row.group, "native");
        assert.equal(row.round, index + 1);
        assert.equal(row.status, 0);
        assert(row.ok && row.hidden && row.restricted);
        assert.equal(row.source, environment.source);
        assert.equal(row.files, input.files);
        assert.equal(row.visible_files, input.files);
        assert.equal(row.skipped, 0);
        assert.equal(row.indexed_files, indexed_files);
        assert.equal(row.declarations, declarations);
        assert(declarations > 0 && indexed_files > 0 && indexed_files <= input.files);
        const { samples } = row;
        let last = 0;
        for (const phase of phases) {
            const sample = samples[phase];
            assert.equal(sample.phase, phase);
            assert(sample.main_ms >= last && sample.rss_bytes > 0);
            last = sample.main_ms;
        }
        // Subtract within the same process. The median of a difference
        // generally differs from the difference of two medians.
        collect("entryMs", samples.preflight.spawn_ms - samples.preflight.main_ms);
        collect("initializeMs", samples.desktop_initialized.main_ms);
        collect("windowMs", samples.first_scene.main_ms - samples.desktop_initialized.main_ms);
        collect("firstSceneMs", samples.first_scene.main_ms);
        collect("openMs", samples.document_opened.main_ms - samples.first_scene.main_ms);
        collect("interactMs", samples.editor_ready.main_ms - samples.document_opened.main_ms);
        collect("readyMs", samples.editor_ready.main_ms);
        collect("externalReadyMs", samples.editor_ready.spawn_ms);
        collect("indexMs", samples.index_complete.main_ms);
        collect("readyMiB", samples.editor_ready.rss_bytes / 2 ** 20);
        collect("idleMiB", samples.settled.rss_bytes / 2 ** 20);
        collect("peakMiB", samples.settled.peak_rss_bytes / 2 ** 20);
        assert(samples.settled.main_ms - samples.index_complete.main_ms + 2 >= environment.settleMs);
    }
    return { fixture: { input, environment, indexed_files, declarations }, series };
}

function stats(values) {
    const sorted = [...values].sort((a, b) => a - b);
    const middle = Math.floor(sorted.length / 2);
    const median = sorted.length % 2 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
    return { median, p95: sorted[Math.ceil(0.95 * sorted.length) - 1] };
}

const files = process.argv.slice(2);
assert.equal(files.length, 2, "Pass the before and after desktop JSONL files");
const [before, after] = files.map(load);
assert.deepEqual(after.fixture, before.fixture, "Inputs, settings or indexed results differ");
const metrics = {};
for (const [name, values] of Object.entries(before.series)) {
    const baseline = stats(values);
    const current = stats(after.series[name]);
    metrics[name] = { baseline, current, delta: current.median - baseline.median };
}
console.log(JSON.stringify({ ...before.fixture, metrics }, null, 2));
