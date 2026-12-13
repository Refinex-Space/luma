---
title: Telemetry
description: "How to control usage metrics and crash reporting in Luma."
---

# Telemetry in Luma

Luma defaults to **off** for both usage metrics and crash reports. Existing explicit preferences still apply. Importing settings from VS Code or Cursor leaves these preferences unchanged.

These controls apply to client telemetry. Hosted services such as Zed AI and real-time collaboration process their own requests and account data.

## Configuring Telemetry Settings

Open Settings ({#kb zed::OpenSettings}) and go to **General → Privacy**. You can also set each option independently in your settings file. The defaults are shown below.

```json [settings]
"telemetry": {
    "diagnostics": false,
    "metrics": false
},
```

## Dataflow

When enabled, usage metrics go to the configured server (Zed by default). Turning metrics off discards queued events. Requests already sent cannot be recalled.

## Types of Telemetry

### Diagnostics

Crash reports consist of a [minidump](https://learn.microsoft.com/en-us/windows/win32/debug/minidump-files) and debug metadata. When diagnostics are enabled and the build has a reporting endpoint, Luma can upload stored crash reports on the next launch.

You can inspect what data is sent in the `CrashInfo` struct in [crates/crashes/src/crashes.rs](https://github.com/zed-industries/zed/blob/main/crates/crashes/src/crashes.rs). See also: [Debugging Crashes](./development/debugging-crashes.md).

### Client-Side Metrics

Client-side telemetry includes:

- File extensions of opened files
- Features and tools used within the editor
- Project statistics (e.g., number of files)
- Frameworks detected in your projects

This data does not include your code or sensitive project details. Events are sent over HTTPS and rate-limited.

Usage data is tied to a random telemetry ID. If you've authenticated, this ID may be linked to your email so Zed can analyze patterns over time and reach out for feedback.

To inspect client events, run {#action zed::OpenTelemetryLog} from the command palette or click `Help > View Telemetry Log`.

For the full list of event types, see the `Event` enum in [telemetry_events.rs](https://github.com/zed-industries/zed/blob/main/crates/telemetry_events/src/telemetry_events.rs).

### Server-Side Metrics

When using Zed's hosted services, Zed collects metadata for rate limiting and billing (e.g., token usage). Zed does not store your prompts or code unless you explicitly share feedback or opt into Edit Prediction training data collection.

For details on AI request paths and opt-in data sharing, see [AI Privacy](./ai/privacy-and-security.md) and [Feedback and Training Data](./ai/ai-improvement.md).

## Zed Business

Administrators on Zed Business can enforce a no-sharing policy org-wide; members can't opt into [Edit Prediction training data sharing](./ai/ai-improvement.md#edit-predictions) or [AI feedback ratings](./ai/ai-improvement.md#ai-feedback-with-ratings). See [Data Sharing](./business/admin-controls.md#data-sharing) in Admin Controls.

<!-- TODO: link to telemetry org-wide disable control once it ships (currently planned for a future release) -->

## Concerns and Questions

If you have concerns about telemetry, you can [open an issue](https://github.com/zed-industries/zed/issues/new/choose) or email hi@zed.dev.
