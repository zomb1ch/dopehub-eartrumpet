#!/usr/bin/env node
// Packs the runtime files of the DopeHub module into
// dist/<id>-<version>.dhmod and writes dist/SHA256SUMS.txt.
//
// Run: npm install && npm run pack
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { zipSync } from "fflate";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const distDir = path.join(root, "dist");

// The package contains only runtime files. Sources, build caches, the
// husky toolchain files and GitHub workflow stay in the repository.
const TOP_LEVEL_FILES = ["module.json", "README.md", "LICENSE"];
const RUNTIME_DIRS = ["bin", "assets"];
const EXCLUDED_NAMES = new Set([".DS_Store", "Thumbs.db", "desktop.ini"]);
const EXCLUDED_EXTENSIONS = new Set([".pdb", ".log", ".ilk", ".lib", ".exp", ".db", ".tmp"]);

function collect(dir, rel = "", files = []) {
  const absolute = path.join(root, dir);
  for (const entry of fs.readdirSync(absolute, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
    const next = path.posix.join(rel, entry.name);
    if (entry.isSymbolicLink()) continue;
    if (entry.isDirectory()) {
      collect(path.join(dir, entry.name), next, files);
    } else if (entry.isFile()) {
      if (EXCLUDED_NAMES.has(entry.name)) continue;
      if (EXCLUDED_EXTENSIONS.has(path.extname(entry.name).toLowerCase())) continue;
      files.push(next);
    }
  }
  return files;
}

const manifestPath = path.join(root, "module.json");
if (!fs.existsSync(manifestPath)) {
  console.error("module.json не найден в корне проекта");
  process.exit(1);
}
const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
for (const field of ["id", "name", "version", "kind"]) {
  if (!manifest[field]) {
    console.error(`module.json: заполните поле ${field}`);
    process.exit(1);
  }
}
if (!/^[a-z0-9][a-z0-9._-]{2,79}$/.test(manifest.id) || !manifest.id.includes(".")) {
  console.error("id должен быть в формате reverse-DNS, например com.dopehub.eartrumpet");
  process.exit(1);
}
if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(manifest.version)) {
  console.error("version должна быть в формате SemVer, например 1.0.0");
  process.exit(1);
}
if (manifest.schemaVersion !== 2) {
  console.error("schemaVersion должен быть равен 2");
  process.exit(1);
}

const files = [];
for (const file of TOP_LEVEL_FILES) {
  if (fs.existsSync(path.join(root, file))) files.push(file);
  else if (file === "module.json") {
    console.error("module.json отсутствует");
    process.exit(1);
  }
}
for (const dir of RUNTIME_DIRS) {
  if (!fs.existsSync(path.join(root, dir))) {
    console.error(`Каталог ${dir}/ не найден. Соберите программу и положите файлы в ${dir}/.`);
    process.exit(1);
  }
  collect(dir, `${dir}/`, files);
}

if (!files.includes("bin/EarTrumpet.exe")) {
  console.error("bin/EarTrumpet.exe не найден. Соберите релиз и скопируйте exe и WebView2Loader.dll в bin/.");
  process.exit(1);
}
if (!files.includes("bin/WebView2Loader.dll")) {
  console.error("bin/WebView2Loader.dll не найден (нужен рядом с EarTrumpet.exe).");
  process.exit(1);
}

const entries = {};
let totalBytes = 0;
for (const rel of files) {
  const data = new Uint8Array(fs.readFileSync(path.join(root, ...rel.split("/"))));
  entries[rel] = data;
  totalBytes += data.length;
}
if (files.length > 2000) {
  console.error(`Слишком много файлов: ${files.length} (лимит DopeHub — 2000)`);
  process.exit(1);
}

const zip = Buffer.from(zipSync(entries, { level: 9 }));
if (zip.length > 250 * 1024 * 1024) {
  console.error("Пакет больше 250 МБ — лимит DopeHub");
  process.exit(1);
}
const fileName = `${manifest.id}-${manifest.version}.dhmod`;
fs.mkdirSync(distDir, { recursive: true });
fs.writeFileSync(path.join(distDir, fileName), zip);
const sha256 = createHash("sha256").update(zip).digest("hex");
fs.writeFileSync(path.join(distDir, "SHA256SUMS.txt"), `${sha256} *${fileName}\n`, "utf8");

console.log(`Готово: dist/${fileName}`);
console.log(`  файлов: ${files.length}, исходных данных: ${(totalBytes / 1024).toFixed(1)} КБ, архив: ${(zip.length / 1024).toFixed(1)} КБ`);
console.log(`  sha256: ${sha256}`);
console.log("  dist/SHA256SUMS.txt");
console.log("\nДальше: закоммитьте изменения, создайте тег v" + manifest.version + " и опубликуйте GitHub Release с файлами из dist/.");
