#!/usr/bin/env node

// Compare runs only after checking the fixture, rank, destination, number
// of declarations, and edit/undo checks. The raw JSONL remains the record.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

function distribution(samples) {
    const ordered = Array.from(samples).sort((a, b) => a - b);
    const quantile = fraction => Number(ordered[Math.ceil(fraction * ordered.length) - 1].toFixed(3));
    return { n: samples.length, median: quantile(0.5), p95: quantile(0.95), max: quantile(1) };
}

function milliseconds(text) {
    const [, value, unit] = text.match(/^([\d.]+)(ns|µs|ms|s)$/u);
    return Number(value) * { ns: 1e-6, "µs": 0.001, ms: 1, s: 1000 }[unit];
}

function summarize(filename) {
    const [input, ...records] = readFileSync(filename, "utf8").trim().split("\n").map(line => JSON.parse(line));
    const results = { input };
    const checks = [];
    assert(input.release, "Expected release measurements");
    for (const group of ["cold", "warm", "replace"]) {
        const runs = records.filter(run => run.group === group);
        if (group === "replace" && runs.length === 0) continue;
        assert.equal(runs.length, group === "replace" ? 3 : input.rounds);
        const samples = new Map();
        function add(key, value) {
            const number = Number(value);
            assert(Number.isFinite(number), "Invalid measurement for " + key);
            if (!samples.has(key)) samples.set(key, []);
            samples.get(key).push(number);
        }
        for (const run of runs) {
            const { events, jumpReceivedMs } = run;
            const log = events.join("\n");
            assert.equal(run.status, 0);
            assert.match(log, /test result: ok\. 1 passed;/);
            add("processMs", run.wallMs);
            if (run.peakBytes) add("peakMiB", run.peakBytes / 2 ** 20);
            for (const [phase, reading] of Object.entries(run.observations)) {
                add(phase + "PeakMiB", reading.peakKiB / 1024);
            }
            if (group === "replace") {
                assert.match(log, /STAGE checked_edit/);
                assert.match(log, /STAGE checked_undo/);
                const matches = [...log.matchAll(/^(first|complete) "([^"]+)" (\S+)(.*)$/gm)];
                assert.equal(matches.length, 4);
                for (const [, stage, query, duration, counts] of matches) {
                    add(stage + " " + query + " ms", milliseconds(duration));
                    if (counts) checks.push([query, counts]);
                }
                for (const action of ["replace", "undo"]) {
                    const duration = events.find(event => event.startsWith(action + " ")).split(" ")[1];
                    add(action + "Ms", milliseconds(duration));
                }
                continue;
            }
            assert(run.cacheBytes > 0);
            add("cacheMiB", run.cacheBytes / 2 ** 20);
            add("scanMs", log.match(/SYMBOL scan=([\d.]+)/)[1]);
            add("firstSegmentMs", log.match(/SYMBOL first_segment_ms=([\d.]+)/)[1]);
            add("firstTargetMs", log.match(/SYMBOL first_target_ms=([\d.]+)/)[1]);
            add("indexMs", log.match(/SYMBOL initial=([\d.]+)/)[1]);
            add("readyMs", log.match(/STAGE ready_ms=([\d.]+)/)[1]);
            const published = log.match(/SYMBOL published_ms=([\d.]+)/);
            if (published) add("publishedMs", published[1]);
            const [, total, parsed, reused, declarations] = log.match(
                /total: (\d+), parsed: (\d+), reused: (\d+), skipped: 0, declarations: (\d+)/,
            );
            assert.equal(group === "cold" ? parsed : reused, total);
            add("indexedFiles", total);
            add("declarations", declarations);
            checks.push([total, declarations]);
            const queries = [...log.matchAll(
                /^SYMBOL query=(\S+) round=(\d+) wall_ms=([\d.]+) results=(\d+) expected_rank=Some\(1\) buffers=0/gm,
            )];
            const queryCount = input.platform ? 7 : 6;
            assert.equal(queries.length, queryCount * 3);
            for (const [, query, round, elapsed, hits] of queries) {
                checks.push([query, round, hits]);
                add(round === "0" ? "queryMs" : "hotQueryMs", elapsed);
            }
            const jumps = events.filter(event => event.startsWith("SYMBOL jump_ms="));
            assert.equal(jumps.length, queryCount * input.jumps);
            if (jumpReceivedMs) assert.equal(jumpReceivedMs.length, jumps.length);
            for (const [ordinal, line] of jumps.entries()) {
                const fields = Object.fromEntries(line.split(" ").slice(1).map(pair => pair.split("=")));
                assert.equal(fields.resident, fields.editor);
                const type = fields.editor === "true" ? "repeat" : "first";
                checks.push([fields.query, fields.path, fields.bytes, type]);
                add(type + "JumpMs", fields.jump_ms);
                let selection = 0;
                for (const step of ["dispatch", "open", "parse", "resolve", "activate", "select", "drain"]) {
                    const elapsed = Number(fields[step + "_ms"]);
                    add(type + "." + step + "Ms", elapsed);
                    if (step !== "drain") selection += elapsed;
                }
                add(type + "SelectionMs", selection);
                if (ordinal > 0 && fields.prepare_ms) add("prepareMs", fields.prepare_ms);
                // The first set also opens documents. Compare only complete
                // later cycles from the parent to include reopening the picker.
                if (ordinal >= queryCount && jumpReceivedMs) {
                    add("cycleMs", jumpReceivedMs[ordinal] - jumpReceivedMs[ordinal - 1]);
                }
            }
        }
        results[group] = Object.fromEntries(Array.from(samples, ([name, values]) => [name, distribution(values)]));
    }
    return { results, checks };
}

const files = process.argv.slice(2);
assert(files.length > 0, "Usage: node script/bench-search-report.mjs before.jsonl [after.jsonl]");
const reports = files.map(summarize);
for (const run of reports.slice(1)) {
    assert.deepEqual(run.results.input, reports[0].results.input);
    assert.deepEqual(run.checks, reports[0].checks);
}
console.log(JSON.stringify(reports.map(report => report.results), null, 2));
