import { spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, readdirSync, realpathSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, resolve } from "node:path";
import { loadEnvFile } from "node:process";
import { createInterface } from "node:readline";

for (const file of [".env.local", ".env"]) {
  if (existsSync(file)) loadEnvFile(file);
}

// 用真实路径：market-service 是符号链接时，cargo 也能按相对路径找到上面的 rust/ 依赖。
const marketService = existsSync("market-service") ? realpathSync("market-service") : resolve("market-service");
const manifest = resolve(marketService, "Cargo.toml");
const target = resolve(marketService, "target");
// 用法：
//   node scripts/start-rust-markets.mjs                     只起 Rust 服务：量化工作台 http://127.0.0.1:3000
//   node scripts/start-rust-markets.mjs --with-playground   另外起 Next 代码运行器（默认 http://127.0.0.1:3001）
//   node scripts/start-rust-markets.mjs --production        对外部署：只起 Next 代码运行器，不起 Rust、不碰本机设置
// （--monitor-only 是旧写法，和不带参数一样。）
const production = process.argv[2] === "--production";
const withPlayground = process.argv[2] === "--with-playground";
const workbenchPort = process.env.PLAYGROUND_WORKBENCH_PORT || "3000";
const appPort = process.env.PLAYGROUND_PORT || process.env.PORT || (production ? "3000" : "3001");
const children = new Set();
const stopping = new AbortController();
const windows = process.platform === "win32";
const executable = `playground-market-service${windows ? ".exe" : ""}`;

async function selectBackend() {
  const platform = `${process.platform}-${process.arch}`;
  const prebuilt = resolve(marketService, "bin", platform, executable);
  if (process.env.PLAYGROUND_BUILD_RUST !== "1" && existsSync(prebuilt)) {
    if (!existsSync(manifest) || !hasNewerBackendInputs(prebuilt)) {
      console.log(`使用预编译 Rust 行情服务（${platform}）。`);
      return prebuilt;
    }
    console.log("Rust 行情服务的源码或数据快照已更新，正在重新编译。");
  }
  if (!existsSync(manifest)) {
    throw new Error(`缺少适用于 ${platform} 的 Rust 后端，请将预编译文件放到 ${prebuilt}。`);
  }
  const build = await buildRust();
  if (build.code !== 0) throw new Error("Rust 行情服务编译失败，请检查 Rust 和 C/C++ 构建工具。");
  return resolve(target, "debug", executable);
}

function hasNewerBackendInputs(prebuilt) {
  const builtAt = statSync(prebuilt).mtimeMs;
  const entries = [
    ...readdirSync(resolve(marketService, "src"), { withFileTypes: true, recursive: true }),
    ...readdirSync(resolve("lib"), { withFileTypes: true }).filter((entry) => entry.name.endsWith(".json")),
  ];
  return [manifest, resolve(marketService, "Cargo.lock"), resolve("scripts", "reviewed-unlocks.json"),
    ...entries.filter((entry) => entry.isFile()).map((entry) => resolve(entry.parentPath, entry.name)),
  ].some((file) => statSync(file).mtimeMs > builtAt);
}

function buildRust() {
  const args = ["build", "--locked", "--manifest-path", manifest, "--target-dir", target];
  const rustupHome = resolve("..", "..", "tmp", "playground-rustup");
  const architecture = { x64: "x86_64", arm64: "aarch64", ia32: "i686" }[process.arch];
  const toolchain = resolve(rustupHome, "toolchains", `stable-${architecture}-pc-windows-msvc`, "bin");
  const cargo = resolve(toolchain, "cargo.exe");
  const rustc = resolve(toolchain, "rustc.exe");
  if (windows && !process.env.RUSTUP_TOOLCHAIN && existsSync(cargo) && existsSync(rustc)) {
    const cargoHome = resolve("..", "..", "tmp", "playground-cargo");
    console.log("使用工作区 Rust 工具链编译行情服务。");
    return start(cargo, args, { env: {
      ...process.env,
      CARGO_HOME: existsSync(cargoHome) ? cargoHome : process.env.CARGO_HOME,
      RUSTC: rustc,
    } }).done;
  }
  const found = findCargo();
  if (!found) {
    throw new Error("找不到可用的 cargo。请先安装 Rust（https://rustup.rs），或把 Rust 工具链的 bin 目录加进 PATH。");
  }
  return start(found.program, args, { env: found.env }).done;
}

/** 找一个能用的 cargo：先看 PATH，再看 ~/.cargo/bin 和 ~/.rustup/toolchains 下的工具链（stable 优先）。 */
function findCargo() {
  if (spawnSync("cargo", ["--version"], { stdio: "ignore" }).status === 0) return { program: "cargo", env: process.env };
  const home = homedir();
  const toolchains = resolve(home, ".rustup", "toolchains");
  const directories = [resolve(home, ".cargo", "bin")];
  if (existsSync(toolchains)) {
    const names = readdirSync(toolchains).sort((a, b) => Number(b.startsWith("stable")) - Number(a.startsWith("stable")));
    directories.push(...names.map((name) => resolve(toolchains, name, "bin")));
  }
  for (const directory of directories) {
    const program = resolve(directory, windows ? "cargo.exe" : "cargo");
    if (!existsSync(program)) continue;
    const env = { ...process.env, PATH: `${directory}${delimiter}${process.env.PATH ?? ""}` };
    if (spawnSync(program, ["--version"], { stdio: "ignore", env }).status === 0) {
      console.log(`使用 ${directory} 里的 Rust 工具链。`);
      return { program, env };
    }
  }
  return null;
}

function start(program, args, { env = process.env, readAddress = false } = {}) {
  const child = spawn(program, args, {
    env, stdio: ["inherit", readAddress ? "pipe" : "inherit", "inherit"],
    detached: !windows, windowsHide: true,
  });
  children.add(child);
  const done = new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code, signal) => resolve({ code, signal }));
  }).finally(() => { children.delete(child); });
  return { child, done };
}

async function ready(stream, exited) {
  const lines = createInterface({ input: stream, crlfDelay: Infinity });
  const connect = new Promise((resolve, reject) => {
    lines.on("line", (line) => {
      const match = /^PLAYGROUND_MARKET_SERVICE_ADDRESS=(127\.0\.0\.1:(\d{1,5}))$/.exec(line);
      if (match && Number(match[2]) > 0 && Number(match[2]) <= 65535) resolve(`http://${match[1]}`);
    });
    lines.once("error", reject);
  });
  const timeout = AbortSignal.timeout(15_000);
  const timedOut = new Promise((_, reject) => {
    timeout.addEventListener("abort", () => reject(new Error("Rust 行情服务启动超时。")), { once: true });
  });
  try {
    return await Promise.race([connect, exited, timedOut]);
  } finally {
    lines.close();
    stream.resume();
  }
}

function stop() {
  if (stopping.signal.aborted) return;
  stopping.abort();
  for (const child of children) {
    if (!child.pid || child.exitCode !== null || child.signalCode !== null) continue;
    if (windows) {
      const taskkill = resolve(process.env.SystemRoot ?? "C:\\Windows", "System32", "taskkill.exe");
      if (spawnSync(taskkill, ["/PID", String(child.pid), "/T", "/F"], { stdio: "ignore", windowsHide: true }).status !== 0) {
        child.kill();
      }
    } else {
      try {
        process.kill(-child.pid, "SIGTERM");
      } catch (error) {
        if (error.code !== "ESRCH") throw error;
      }
    }
  }
}

process.once("SIGINT", stop);
process.once("SIGTERM", stop);

function startPlayground(env) {
  const args = ["node_modules/next/dist/bin/next", production ? "start" : "dev",
    "--hostname", production ? "0.0.0.0" : "127.0.0.1", "--port", appPort];
  const next = start(process.execPath, args, { env });
  if (!production) console.log(`代码运行器：http://127.0.0.1:${appPort}`);
  return next.done.then((outcome) => {
    if (outcome.code !== 0 && !stopping.signal.aborted) throw new Error("Next.js 已异常退出。");
    return outcome;
  });
}

try {
  if (production) {
    // 对外部署只提供代码运行器；量化工作台、下单和本机设置都只在本机模式下有。
    await startPlayground(process.env);
  } else {
    const binary = await selectBackend();
    stopping.signal.throwIfAborted();
    const noProxy = [process.env.no_proxy ?? process.env.NO_PROXY, "127.0.0.1", "::1"].filter(Boolean).join(",");
    const env = { ...process.env, NO_PROXY: noProxy, no_proxy: noProxy,
      PLAYGROUND_LOCAL_SETTINGS: "1",
      PLAYGROUND_MARKET_SERVICE_TOKEN: randomBytes(32).toString("hex"),
    };
    // 量化工作台的页面和接口都由 Rust 直接提供，固定在 3000（PLAYGROUND_WORKBENCH_PORT 可改）。
    const backend = start(binary, [], {
      env: { ...env, PLAYGROUND_MARKET_SERVICE_BIND: `127.0.0.1:${workbenchPort}` }, readAddress: true,
    });
    const backendExit = backend.done.then(({ code }) => { throw new Error(`Rust 行情服务已退出（${code ?? "signal"}）。`); });
    const backendUrl = await ready(backend.child.stdout, backendExit);
    stopping.signal.throwIfAborted();
    if (withPlayground) {
      await Promise.race([startPlayground({ ...process.env, NEXT_PUBLIC_WORKBENCH_URL: backendUrl }), backendExit]);
    } else {
      await backendExit;
    }
  }
} catch (error) {
  if (!stopping.signal.aborted) {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 1;
  }
} finally {
  stop();
}
