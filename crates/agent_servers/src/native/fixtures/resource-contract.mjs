// Each runtime must round-trip the opaque reference returned by its own host.
const actions = ["database.catalog", "ssh.browse", "browser.snapshot"];
let index = 0, reference;
export function resourceStep(output) {
  if (index > 0) {
    const phase = (index - 1) % 4;
    const group = actions[Math.floor((index - 1) / 4)].split(".")[0];
    let data;
    const text = Array.isArray(output) ? output.find(value => value.text)?.text : output;
    try { data = JSON.parse(text)?.data; } catch { /* the refusal is a plain reason */ }
    if (phase === 0) {
      reference = data?.resources?.[0]?.reference;
      if (!reference || data.resources.length !== 1 || String(text).includes("local-target-only")) return { text: "resource list failed" };
    } else if (phase === 1) {
      if (data?.marker !== "approved-" + group) return { text: "resource read failed" };
    } else if (data || !/denied|revoked|not_shared/i.test(String(text))) {
      return { text: "unexpected resource response at " + index };
    }
  }
  if (index === actions.length * 4) return { text: "resources verified" };
  const action = actions[Math.floor(index / 4)];
  const list = index++ % 4 === 0;
  return { resource: true, input: list ? { action: action.split(".")[0] + ".list" } : { action, reference } };
}
