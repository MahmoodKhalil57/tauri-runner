import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";

const root = process.cwd();
const command = process.argv[2];
const cache = path.join(root, "node_modules", ".cache");
const shared = path.join(cache, "tauri-runner");
const app = command === "build" ? path.join(cache, "tauri-runner-build") : shared;
const out = path.join(app, "src-tauri");
const target = path.join(cache, "tauri-runner-target");
const rel = (to: string) => path.relative(out, to).split(path.sep).join("/");
const bin = path.join(root, "node_modules", ".bin", "tauri");
const pkg = JSON.parse(readFileSync(path.join(root, "package.json"), "utf8")) as {
  name: string;
  version?: string;
  dependencies?: Record<string, string>;
};
const brandingFile = path.join(root, "base-seed/globals/branding.json");
const branding = existsSync(brandingFile) ? (JSON.parse(readFileSync(brandingFile, "utf8")) as { name?: string }) : {};
const title = branding.name ?? pkg.name;
const dev = command !== "build";
const spec = pkg.dependencies?.["tauri-runner"] ?? "";
const tag = /#(v[\w.-]+)$/.exec(spec)?.[1];
const crate = tag
  ? `{ git = "https://github.com/MahmoodKhalil57/tauri-runner.git", tag = "${tag}" }`
  : `{ git = "https://github.com/MahmoodKhalil57/tauri-runner.git", branch = "main" }`;
const crateName = pkg.name.replace(/[^a-z0-9_]/gi, "_").toLowerCase();

const write = (rel: string, text: string) => {
  const file = path.join(out, rel);
  mkdirSync(path.dirname(file), { recursive: true });
  if (!existsSync(file) || readFileSync(file, "utf8") !== text) writeFileSync(file, text);
};

write(
  "Cargo.toml",
  `[package]
name = "${crateName}"
version = "${pkg.version ?? "0.1.0"}"
edition = "2024"
rust-version = "1.90"
publish = false

[build-dependencies]
tauri-build = { version = "2.7.6" }

[dependencies]
tauri = { version = "2.12.7", features = [] }
tauri-runner = ${crate}
`,
);
write("build.rs", "fn main() {\n    tauri_build::build()\n}\n");
write(
  "src/main.rs",
  '#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]\n\nfn main() {\n    tauri_runner::run(tauri::generate_context!());\n}\n',
);
write(
  "capabilities/default.json",
  JSON.stringify(
    {
      $schema: "../gen/schemas/desktop-schema.json",
      identifier: "default",
      description: "enables the default permissions",
      windows: ["main"],
      permissions: ["core:default"],
    },
    null,
    2,
  ) + "\n",
);
write(
  "tauri.conf.json",
  JSON.stringify(
    {
      $schema: rel(path.join(root, "node_modules/@tauri-apps/cli/config.schema.json")),
      productName: title,
      version: pkg.version ?? "0.1.0",
      identifier: `com.${crateName.replace(/_/g, "")}.desktop${dev ? ".dev" : ""}`,
      build: {
        frontendDist: rel(path.join(root, "dist-desktop")),
        devUrl: "http://localhost:5299",
        beforeDevCommand: { script: "bun run desktop:web", cwd: root },
        beforeBuildCommand: { script: "bun run desktop:web:build", cwd: root },
      },
      app: {
        windows: [
          {
            title: dev ? `${title} (dev)` : title,
            width: 1280,
            height: 860,
            minWidth: 360,
            minHeight: 600,
            resizable: true,
            fullscreen: false,
          },
        ],
        security: { csp: null },
      },
      bundle: {
        active: true,
        targets: "all",
        icon: ["icons/32x32.png", "icons/128x128.png", "icons/128x128@2x.png", "icons/icon.icns", "icons/icon.ico"],
      },
    },
    null,
    2,
  ) + "\n",
);

const icon = path.join(root, "public/icons/icon-512.png");
if (!existsSync(path.join(out, "icons/icon.ico")) && existsSync(icon)) {
  const run = spawnSync(bin, ["icon", icon, "-o", path.join(out, "icons")], {
    cwd: root,
    stdio: "inherit",
    shell: true,
  });
  if (run.status !== 0) process.exit(run.status ?? 1);
}
console.log(`The desktop shell for ${title} is ready${tag ? ` with tauri-runner ${tag}` : ""}.`);

function install() {
  const local = process.env.LOCALAPPDATA;
  const built = path.join(target, "release", `${crateName}.exe`);
  if (process.platform !== "win32" || !local || !existsSync(built)) return;
  const dir = path.join(local, title);
  const exe = path.join(dir, `${title}.exe`);
  const old = path.join(dir, `${title}.old.exe`);
  mkdirSync(dir, { recursive: true });
  try {
    rmSync(old, { force: true });
  } catch {
    console.log(`${old} is still running, so it stays until it closes.`);
  }
  if (existsSync(exe)) renameSync(exe, existsSync(old) ? path.join(dir, `${title}.${Date.now()}.old.exe`) : old);
  copyFileSync(built, exe);
  writeFileSync(path.join(shared, "installed.json"), JSON.stringify({ path: exe }, null, 2) + "\n");
  console.log(`Installed ${title} at ${exe}.`);
}

if (command === "dev" || command === "build") {
  const run = spawnSync(bin, [command, ...process.argv.slice(3)], {
    cwd: app,
    stdio: "inherit",
    shell: true,
    env: { ...process.env, CARGO_TARGET_DIR: target },
  });
  if (command === "build" && run.status === 0) install();
  process.exit(run.status ?? 1);
}
