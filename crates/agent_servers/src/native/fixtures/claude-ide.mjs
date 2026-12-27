import { url } from "./claude-messages.mjs";
import { createDriver as openSdk } from "./claude.mjs";
import * as sdk from "@anthropic-ai/claude-agent-sdk";

async function createDriver(params) {
  return openSdk(params, {
    ...sdk,
    query(args) {
      args.options.env.ANTHROPIC_BASE_URL = url;
      return sdk.query(args);
    },
  });
}
