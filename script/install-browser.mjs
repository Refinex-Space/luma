import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { createReadStream } from "node:fs";
import { access, mkdir, mkdtemp, readFile, rename, rm } from "node:fs/promises";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";

const version = "45.7.0";
const hashes = {
  "darwin-arm64": "6ccded869a1211225ae94258a0988429fe02aedbdafd979e09fb91c9445a01b3",
  "darwin-x64": "1c1610dd4f2176690ad8b89a4db62f1beef155c05db372bd5c5c4493f5bc3091",
  "linux-arm64": "34f0aa414768e9703a00dc64fcd9e318ed4a65fa182e4ccac5e6b2e86c1121a8",
  "linux-x64": "12d485d751fd7b301898d7186704f8826e639d9d246be12edc7f3bb0090e768d",
  "win32-arm64": "b4756526bc623e05e30449d5b514f7bd80e4b0c9179bffd0ef3898d88b6f3c4f",
  "win32-x64": "911cf1d9f6f0af55971f53a3e316b5c22706eaba6c54095f976446932c3cfd82",
};

const { values } = parseArgs({
  options: { "user-data-dir": { type: "string" }, archive: { type: "string" } },
});
const { platform, arch, env } = process;
const target = platform + "-" + arch;
if (!hashes[target]) throw new Error("Unsupported browser runtime: " + target);
const roots = {
  darwin: join(homedir(), "Library", "Application Support", "Luma"),
  win32: join(env.LOCALAPPDATA || join(homedir(), "AppData", "Local"), "Luma"),
  linux: join(env.FLATPAK_XDG_DATA_HOME || env.XDG_DATA_HOME || join(homedir(), ".local", "share"), "luma"),
};
const parent = join(resolve(values["user-data-dir"] || roots[platform]), "browser");
const destination = join(parent, version);
await mkdir(parent, { recursive: true, mode: 0o700 });
const temp = await mkdtemp(join(parent, ".install-"));
try {
  const file = "electron-v" + version + "-" + target + ".zip";
  const archive = values.archive ? resolve(values.archive) : join(temp, file);
  if (!values.archive) {
    execFileSync(platform === "win32" ? "curl.exe" : "curl", [
      "--fail", "--location", "--proto", "=https", "--retry", "2", "--output", archive,
      "https://github.com/electron/electron/releases/download/v" + version + "/" + file,
    ], { stdio: "inherit" });
  }
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(archive)) hash.update(chunk);
  if (hash.digest("hex") !== hashes[target]) throw new Error("Electron SHA-256 mismatch");
  const stage = join(temp, "dist");
  await mkdir(stage);
  if (platform === "win32") {
    execFileSync("tar.exe", ["-xf", archive, "-C", stage]);
  } else {
    execFileSync("unzip", ["-q", archive, "-d", stage]);
  }
  if ((await readFile(join(stage, "version"), "utf8")).trim() !== version) throw new Error("Wrong runtime version");
  for (const entry of ["LICENSE", "LICENSES.chromium.html", {
    darwin: "Electron.app/Contents/MacOS/Electron", win32: "electron.exe", linux: "electron",
  }[platform]]) await access(join(stage, entry));
  await rename(stage, destination);
  console.log("Installed Luma Browser runtime in " + destination);
} finally {
  await rm(temp, { recursive: true, force: true });
}
