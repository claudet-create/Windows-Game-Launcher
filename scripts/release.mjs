// Makes the version for sharing: `node scripts/release.mjs`. Leaves release/<version>/ with a zip that
// runs without installing, the source that goes with it (GPL), their checksums, and an installer if
// Tauri's NSIS is already on this PC (`npx tauri build --bundles nsis` downloads it once).
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(dirname(fileURLToPath(import.meta.url)));
const text = (cmd, args, cwd = root) => execFileSync(cmd, args, { cwd, encoding: "utf8", maxBuffer: 1 << 28 });
const fail = (why) => {
  console.error(why);
  process.exit(1);
};

const { version, dependencies } = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
if (!readFileSync(join(root, "src-tauri/Cargo.toml"), "utf8").includes(`\nversion = "${version}"`)) fail("package.json and Cargo.toml have different versions");
if (text("git", ["status", "--porcelain"]).trim()) fail("Commit first: the source has to match the programs");
const out = join(root, "release", version);
if (existsSync(out)) fail(`${out} is already there: raise the version`);

// A target folder of its own: it can build while WGL runs, and paths in the programs don't name this PC's user.
const target = join(root, "src-tauri/target/share");
const tools = join(process.env.LOCALAPPDATA, "tauri");
const nsis = existsSync(tools) && readdirSync(tools).some((f) => f.startsWith("NSIS"));
mkdirSync(target, { recursive: true });
const licences = join(target, "THIRD-PARTY.txt");
writeFileSync(licences, thirdParty());
const config = JSON.stringify({ bundle: { resources: { [licences]: "THIRD-PARTY.txt" } } });
execFileSync(process.execPath, [join(root, "node_modules/@tauri-apps/cli/tauri.js"), "build", "--config", config, ...(nsis ? ["--bundles", "nsis"] : ["--no-bundle"])], {
  cwd: root,
  stdio: "inherit",
  env: { ...process.env, CARGO_TARGET_DIR: target, CARGO_ENCODED_RUSTFLAGS: `--remap-path-prefix=${homedir()}=~`, CFLAGS: `/d1trimfile:${homedir()}\\` }, // the second for the parts in C
});
const programs = ["wgl.exe", "wgl-fg.exe"].map((f) => join(target, "release", f));
for (const p of programs) {
  const inside = readFileSync(p).toString("latin1").toLowerCase();
  const home = homedir().toLowerCase();
  if ([home, home.replaceAll("\\", "/"), home.replaceAll("\\", "\\\\")].some((h) => inside.includes(h))) fail(`${basename(p)} names this PC's user folder`);
}

/** The licences of everything built in, which their authors ask to be passed on. */
function thirdParty() {
  const meta = JSON.parse(text("cargo", ["metadata", "--format-version", "1", "--locked", "--filter-platform", "x86_64-pc-windows-msvc"], join(root, "src-tauri")));
  const used = new Set(meta.resolve.nodes.map((n) => n.id));
  const parts = [
    ...meta.packages.filter((p) => used.has(p.id) && p.name !== "wgl").map((p) => ({ name: `${p.name} ${p.version}`, license: p.license ?? "see below", link: p.repository, dir: dirname(p.manifest_path) })),
    ...Object.keys(dependencies).map((name) => {
      const dir = join(root, "node_modules", name);
      const p = JSON.parse(readFileSync(join(dir, "package.json"), "utf8"));
      return { name: `${name} ${p.version}`, license: p.license, link: p.repository?.url, dir };
    }),
  ];
  return parts
    .map(({ name, license, link, dir }) => {
      const files = readdirSync(dir).filter((f) => /^(licen[sc]e|copying|copyright|notice|unlicense)/i.test(f) && statSync(join(dir, f)).isFile());
      return [`${"=".repeat(80)}\n${name} (${license})${link ? `\n${link}` : ""}`, ...files.map((f) => readFileSync(join(dir, f), "utf8").trim())].join("\n\n");
    })
    .join("\n\n");
}

const name = `WGL-${version}`;
const folder = join(out, name);
mkdirSync(folder, { recursive: true });
for (const p of programs) copyFileSync(p, join(folder, basename(p)));
copyFileSync(join(root, "LICENSE"), join(folder, "LICENSE.txt"));
copyFileSync(join(root, "src-tauri/src/fg/shaders/LICENSE-FSR.txt"), join(folder, "LICENSE-FSR.txt"));
copyFileSync(join(root, "scripts/README-players.txt"), join(folder, "README.txt"));
copyFileSync(licences, join(folder, "THIRD-PARTY.txt"));
execFileSync(join(process.env.SystemRoot, "System32/tar.exe"), ["-a", "-c", "-f", `${name}-portable.zip`, name], { cwd: out });
rmSync(folder, { recursive: true });
text("git", ["archive", "--format=zip", `--prefix=${name}-source/`, "-o", join(out, `${name}-source.zip`), "HEAD", "--", ".", ":(exclude)docs"]);
if (nsis) copyFileSync(join(target, "release/bundle/nsis", `WGL_${version}_x64-setup.exe`), join(out, `${name}-setup.exe`));

const files = readdirSync(out);
writeFileSync(join(out, "SHA256SUMS.txt"), files.map((f) => `${createHash("sha256").update(readFileSync(join(out, f))).digest("hex")}  ${f}\n`).join(""));
console.log(`\n${out}`);
for (const f of files) console.log(`  ${f}  ${(statSync(join(out, f)).size / 1024 ** 2).toFixed(1)} MB`);
