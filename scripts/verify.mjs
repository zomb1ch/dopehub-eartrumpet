#!/usr/bin/env node
// Verifies the packaged .dhmod against the DopeHub module guide:
//   * module.json is at the archive root;
//   * manifest is valid for the selected kind;
//   * the run command exists inside the package;
//   * SHA256SUMS.txt matches the archive.
// Run after `npm run pack`: npm run verify
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";
import { unzipSync } from "fflate";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const dist = path.join(root, "dist");
const manifest = JSON.parse(fs.readFileSync(path.join(root, "module.json"), "utf8"));
const fileName = `${manifest.id}-${manifest.version}.dhmod`;
const archivePath = path.join(dist, fileName);
let failed = false;

function ok(condition, label) {
  console.log(`${condition ? "ok  " : "FAIL"} ${label}`);
  if (!condition) failed = true;
}

ok(fs.existsSync(archivePath), `архив существует: dist/${fileName}`);
if (!fs.existsSync(archivePath)) process.exit(1);

const bytes = fs.readFileSync(archivePath);
const entries = unzipSync(new Uint8Array(bytes));
const names = Object.keys(entries).sort();
ok(names.includes("module.json"), "module.json лежит в корне архива");
const packaged = JSON.parse(Buffer.from(entries["module.json"]).toString("utf8"));
ok(packaged.schemaVersion === 2, "schemaVersion = 2");
ok(/^[a-z0-9][a-z0-9._-]{2,79}$/.test(packaged.id) && packaged.id.includes("."), "корректный reverse-DNS id");
ok(packaged.kind === "program", "kind = program");
ok(typeof packaged.version === "string" && /^\d+\.\d+\.\d+/.test(packaged.version), "SemVer-версия указана");
ok(packaged.minHubVersion === "0.2.0", "minHubVersion = 0.2.0");
ok(Boolean(packaged.run && packaged.run.command), "команда run указана");
ok(!("apply" in packaged) && !("revert" in packaged) && !("install" in packaged) && !("uninstall" in packaged), "лишних команд для program нет");

const command = String(packaged.run?.command || "");
ok(!path.isAbsolute(command) && !command.includes(".."), "run.command — относительный путь внутри пакета");
ok(names.includes(command.replaceAll("\\", "/")), `run.command существует в пакете: ${command}`);
ok(names.includes("bin/WebView2Loader.dll"), "WebView2Loader.dll упакован рядом с exe");
for (const name of names) {
  ok(!name.startsWith("/") && !name.includes("..") && !name.includes("\\"), `безопасный путь: ${name}`);
}
ok(names.length <= 2000, `файлов не больше 2000 (${names.length})`);
const maxFile = Math.max(...names.map((name) => entries[name].length));
ok(maxFile <= 80 * 1024 * 1024, `самый большой файл не больше 80 МБ (${(maxFile / 1048576).toFixed(2)} МБ)`);

const sums = fs.readFileSync(path.join(dist, "SHA256SUMS.txt"), "utf8").trim().split(/\r?\n/);
const expected = createHash("sha256").update(bytes).digest("hex");
const line = sums.find((row) => row.endsWith(`*${fileName}`) || row.endsWith(` ${fileName}`));
ok(Boolean(line), "SHA256SUMS.txt содержит строку для .dhmod");
ok(Boolean(line && line.startsWith(expected)), "SHA-256 архива совпадает с SHA256SUMS.txt");
ok(!names.some((name) => name.startsWith("src/") || name.startsWith("target/") || name.startsWith("node_modules/")), "исходники и кэши не попали в пакет");
ok(names.includes("README.md") && names.includes("LICENSE"), "README.md и LICENSE в пакете");

console.log(`\nФайлов в пакете: ${names.length}, размер: ${(bytes.length / 1024).toFixed(1)} КБ, sha256: ${expected}`);
if (failed) {
  console.error("Проверка пакета не пройдена");
  process.exit(1);
}
console.log("Проверка пакета пройдена");
