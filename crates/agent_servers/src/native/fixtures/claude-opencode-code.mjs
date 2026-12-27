// Only the sandboxed SDK tests import this model. A replacement must use the
// opaque reference returned over the provider's own tool-result channel.
import { readFileSync } from "node:fs";
const contract = JSON.parse(readFileSync(new URL("./code-contract.json", import.meta.url)));
import { resourceStep } from "./resource-contract.mjs";
let step = 0, reference, stale, check = 0, probingResources = false;
function nextProbe() {
  if (check < contract.length) return { input: { ...contract[check++], reference: stale } };
  probingResources = true;
  return resourceStep();
}

function codeResult(content) {
  if (typeof content === "string") {
    try { return JSON.parse(content); } catch { return; }
  }
  if (Array.isArray(content)) return content.map(part => codeResult(part.text)).find(value => value?.version === 1);
}

export function reply(schema, output) {
  if (!schema?.required?.includes("action") ||
      !["action", "reference", "value"].every(key => schema.properties?.[key]?.type === "string")) {
    return { text: "code tool not discovered" };
  }
  if (probingResources) {
    const response = resourceStep(output);
    if (response.input) return response;
    probingResources = false;
    return response.text === "resources verified" ? { text: "edit received" } : response;
  }
  if (output === undefined) {
    step++;
    if (step === 1 || step === 6) return { input: { action: "selection" } };
    const value = { 2: "DeniedOrder", 3: "ApprovedOrder", 4: "PlanOrder", 5: "RevokedOrder" }[step];
    if (!value || !reference) return { text: "missing selection reference" };
    return { input: { action: "replace", reference, value } };
  }
  const result = codeResult(output);
  if (step === 3 && stale) {
    const expected = ["test", "build"].includes(contract[check - 1].action) ? "read_only" : "stale";
    if (result?.version || !JSON.stringify(output).includes(expected)) return { text: "unexpected response at probe " + check };
    return nextProbe();
  }
  if (step === 2 || step >= 4) {
    const withheld = !result?.version && /denied|revoked|read_only|withdrawn/i.test(JSON.stringify(output))
      && !/DraftOrder|ApprovedOrder|applied/.test(JSON.stringify(output));
    return { text: withheld ? "withheld" : "unexpected disclosure" };
  }
  if (result?.version !== 1 || !result.reference || !result.locations?.length) return { text: "missing code result" };
  if (step === 1 && result.action === "selection" && result.data?.unsaved && result.data.text === "DraftOrder") {
    reference = result.reference;
    return { text: "unsaved selection received" };
  }
  if (step === 3 && result.action === "replace" && result.data?.applied && result.reference !== reference) {
    stale = reference;
    reference = result.reference;
    return nextProbe();
  }
  return { text: "incorrect code result" };
}
