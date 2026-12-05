import { afterAll, beforeAll, expect, test } from "bun:test";
import { chmodSync, unlinkSync } from "fs";
import { bunEnv, bunExe, tempDir, tempDirWithFiles } from "harness";
import { join } from "path";
import { TestRegistry } from "registry";

const registry = new TestRegistry();

beforeAll(async () => {
  await registry.start();
});

afterAll(() => {
  registry.stop();
});

async function spawnBun(cmd: string[], cwd: string) {
  await using proc = Bun.spawn({ cmd: [bunExe(), ...cmd], cwd, env: bunEnv, stdout: "pipe", stderr: "pipe" });
  const [stdout, stderr, exitCode] = await Promise.all([proc.stdout.text(), proc.stderr.text(), proc.exited]);
  return { stdout, stderr, exitCode };
}

function bunfig(registryUrl: string, linker?: "isolated") {
  let text = `[install]\ncache = false\nregistry = "${registryUrl}"\n`;
  if (linker) text += `linker = "${linker}"\n`;
  return text;
}

// Each test has its own tempDir and spawns its own processes; nothing is shared.
test.concurrent("workspace devDependencies should take priority over peerDependencies for resolution", async () => {
  await using dir = tempDir("dev-peer-priority", {
    "package.json": JSON.stringify({
      name: "test-monorepo",
      version: "1.0.0",
      workspaces: ["packages/*"],
    }),
    "bunfig.toml": bunfig(registry.registryUrl(), "isolated"),
    "packages/lib/package.json": JSON.stringify({
      name: "lib",
      version: "1.0.0",
      devDependencies: {
        "no-deps": "workspace:*", // workspace protocol for dev
      },
      peerDependencies: {
        "no-deps": "1.0.0", // would resolve from the registry
      },
    }),
    "packages/lib/test.js": `console.log(require("no-deps").version);`,
    // Workspace provides 2.0.0; the peer range asks for 1.0.0.
    "packages/no-deps/package.json": JSON.stringify({
      name: "no-deps",
      version: "2.0.0",
      main: "index.js",
    }),
    "packages/no-deps/index.js": `module.exports = { version: "2.0.0-workspace" };`,
  });

  // Initial install against the local registry.
  {
    const { stderr, exitCode } = await spawnBun(["install"], String(dir));
    expect(stderr).not.toContain("error:");
    expect(exitCode).toBe(0);
  }

  // The devDependency (workspace) must win: only the workspace entry is recorded.
  const lockfile = await Bun.file(join(String(dir), "bun.lock")).text();
  expect(lockfile).toContain("no-deps@workspace:packages/no-deps");
  expect(lockfile).not.toContain(registry.registryUrl());

  // Re-install with the registry pointed at a server that fails every request. If
  // bun tried to re-resolve the peer dependency it would hit this server.
  let registryHits = 0;
  await using deadRegistry = Bun.serve({
    port: 0,
    fetch() {
      registryHits++;
      return new Response("unreachable", { status: 500 });
    },
  });
  await Bun.write(join(String(dir), "bunfig.toml"), bunfig(String(deadRegistry.url), "isolated"));

  {
    const { stderr, exitCode } = await spawnBun(["install"], String(dir));
    expect(stderr).not.toContain("error:");
    expect(exitCode).toBe(0);
  }
  expect(registryHits).toBe(0);

  // The linked module is the workspace copy (devDependency), not the registry 1.0.0.
  const { stdout, stderr, exitCode } = await spawnBun(["packages/lib/test.js"], String(dir));
  expect(stderr).toBe("");
  expect(stdout.trim()).toBe("2.0.0-workspace");
  expect(exitCode).toBe(0);
});

test.concurrent("devDependencies and peerDependencies with different versions should coexist", async () => {
  await using dir = tempDir("dev-peer-different-versions", {
    "package.json": JSON.stringify({
      name: "test-monorepo",
      version: "1.0.0",
      workspaces: ["packages/*"],
    }),
    "bunfig.toml": bunfig(registry.registryUrl(), "isolated"),
    "packages/lib/package.json": JSON.stringify({
      name: "lib",
      version: "1.0.0",
      devDependencies: {
        "utils": "1.0.0",
      },
      peerDependencies: {
        "utils": "^1.0.0",
      },
    }),
    "packages/utils/package.json": JSON.stringify({
      name: "utils",
      version: "1.0.0",
      main: "index.js",
    }),
    "packages/utils/index.js": `module.exports = { version: "1.0.0" };`,
  });

  const { stderr, exitCode } = await spawnBun(["install"], String(dir));
  expect(stderr).not.toContain("error:");
  expect(exitCode).toBe(0);

  const lockfile = await Bun.file(join(String(dir), "bun.lock")).text();
  expect(lockfile).toContain("utils@workspace:packages/utils");
  expect(lockfile).not.toContain(registry.registryUrl());
});

test.concurrent("dependency behavior comparison prioritizes devDependencies", async () => {
  // No workspace here: both ranges resolve against the registry. The devDependency
  // pins 1.0.0 while the peerDependency range would otherwise float to 1.1.0.
  await using dir = tempDir("behavior-comparison", {
    "package.json": JSON.stringify({
      name: "test-app",
      version: "1.0.0",
      devDependencies: {
        "no-deps": "1.0.0",
      },
      peerDependencies: {
        "no-deps": "^1.0.0",
      },
    }),
    "bunfig.toml": bunfig(registry.registryUrl()),
  });

  const { stderr, exitCode } = await spawnBun(["install"], String(dir));
  expect(stderr).not.toContain("error:");
  expect(exitCode).toBe(0);

  // devDependency wins: 1.0.0 is installed, not the 1.1.0 the peer range would pick.
  const lockfile = await Bun.file(join(String(dir), "bun.lock")).text();
  expect(lockfile).toContain("no-deps@1.0.0");
  expect(lockfile).not.toContain("no-deps@1.1.0");

  const installed = await Bun.file(join(String(dir), "node_modules", "no-deps", "package.json")).json();
  expect(installed).toMatchObject({ name: "no-deps", version: "1.0.0" });
});

test.concurrent("Next.js monorepo scenario should not make unnecessary network requests", async () => {
  // Same shape as the original Next.js canary repro but with a registry package that
  // has no transitive dependencies. The devDependency is a plain semver that matches
  // the workspace package; the peerDependency range would pull a different version
  // from the registry if it took priority.
  await using dir = tempDir("nextjs-monorepo", {
    "package.json": JSON.stringify({
      name: "nextjs-monorepo",
      version: "1.0.0",
      workspaces: ["packages/*"],
    }),
    "bunfig.toml": bunfig(registry.registryUrl(), "isolated"),
    "packages/web/package.json": JSON.stringify({
      name: "web",
      version: "1.0.0",
      devDependencies: {
        "no-deps": "2.0.0", // matches the workspace package exactly
      },
      peerDependencies: {
        "no-deps": "^1.0.0", // would resolve to 1.1.0 from the registry
      },
    }),
    "packages/web/test.js": `console.log(require("no-deps").version);`,
    "packages/no-deps/package.json": JSON.stringify({
      name: "no-deps",
      version: "2.0.0",
      main: "index.js",
    }),
    "packages/no-deps/index.js": `module.exports = { version: "2.0.0-workspace" };`,
  });

  // Initial install against the local registry.
  {
    const { stderr, exitCode } = await spawnBun(["install"], String(dir));
    expect(stderr).not.toContain("error:");
    expect(exitCode).toBe(0);
  }

  // The devDependency (workspace) must win: no registry tarball is recorded.
  const lockfile = await Bun.file(join(String(dir), "bun.lock")).text();
  expect(lockfile).toContain("no-deps@workspace:packages/no-deps");
  expect(lockfile).not.toContain(registry.registryUrl());

  // Re-install with a registry that fails every request. devDependencies taking
  // priority means the workspace copy is already linked and no lookup is needed.
  let registryHits = 0;
  await using deadRegistry = Bun.serve({
    port: 0,
    fetch() {
      registryHits++;
      return new Response("unreachable", { status: 500 });
    },
  });
  await Bun.write(join(String(dir), "bunfig.toml"), bunfig(String(deadRegistry.url), "isolated"));

  {
    const { stderr, exitCode } = await spawnBun(["install"], String(dir));
    expect(stderr).not.toContain("error:");
    expect(exitCode).toBe(0);
  }
  expect(registryHits).toBe(0);

  // The linked module is the workspace copy (devDependency), not the registry copy.
  const { stdout, stderr, exitCode } = await spawnBun(["packages/web/test.js"], String(dir));
  expect(stderr).toBe("");
  expect(stdout.trim()).toBe("2.0.0-workspace");
  expect(exitCode).toBe(0);
});

function latestRegistry() {
  const requests: string[] = [];
  const integrity = `sha512-${Buffer.alloc(64).toString("base64")}`;
  const registry = Bun.serve({
    port: 0,
    fetch(request) {
      const path = new URL(request.url).pathname;
      requests.push(path);
      if (path !== "/floating") return new Response("Unexpected registry request", { status: 404 });
      return Response.json({
        name: "floating",
        "dist-tags": { latest: "2.0.0" },
        versions: Object.fromEntries(
          ["1.0.0", "2.0.0"].map(version => [
            version,
            {
              name: "floating",
              version,
              dist: { tarball: `${registry.url}floating/-/floating-${version}.tgz`, integrity },
            },
          ]),
        ),
      });
    },
  });
  return { registry, requests, integrity };
}

for (const scenario of [
  "workspace",
  "root",
  "workspace-external-peer",
  "root-external-peer",
  "prepare-only",
  "dependency-edit",
] as const) {
  test(`frozen text lockfile retains locked versions except for genuine dependency edits: ${scenario}`, async () => {
    const { registry, requests, integrity } = latestRegistry();
    try {
      const duplicateAtRoot = scenario === "root" || scenario === "root-external-peer";
      const externalPeer = scenario === "workspace-external-peer" || scenario === "root-external-peer";
      const edited = scenario === "dependency-edit";
      const declarations = {
        devDependencies: { b: "workspace:*", floating: "latest" },
        ...(["workspace", "root"].includes(scenario) || externalPeer
          ? { peerDependencies: { b: externalPeer ? "^2.0.0" : "workspace:*" } }
          : {}),
      };
      const currentDeclarations = {
        ...declarations,
        devDependencies: { ...declarations.devDependencies, floating: edited ? "^2.0.0" : "latest" },
      };
      const root = { name: "root", workspaces: ["packages/*"], ...(duplicateAtRoot ? currentDeclarations : {}) };
      const workspace = {
        name: "a",
        version: "1.0.0",
        ...(!duplicateAtRoot ? currentDeclarations : {}),
        ...(scenario === "prepare-only" ? { scripts: { prepare: "echo local-prepare" } } : {}),
      };
      const initialLock = JSON.stringify({
        lockfileVersion: 2,
        configVersion: 1,
        workspaces: {
          "": { name: "root", ...(duplicateAtRoot ? declarations : {}) },
          "packages/a": { name: "a", version: "1.0.0", ...(!duplicateAtRoot ? declarations : {}) },
          "packages/b": { name: "b", version: "1.0.0" },
        },
        packages: {
          a: ["a@workspace:packages/a"],
          b: ["b@workspace:packages/b"],
          floating: ["floating@1.0.0", "", {}, integrity],
        },
      });
      const dir = tempDirWithFiles("frozen-workspace-dev-peer", {
        "package.json": JSON.stringify(root),
        "packages/a/package.json": JSON.stringify(workspace),
        "packages/b/package.json": JSON.stringify({ name: "b", version: "1.0.0" }),
        "bun.lock": initialLock,
      });
      const proc = Bun.spawn({
        cmd: [
          bunExe(),
          "install",
          "--frozen-lockfile",
          "--lockfile-only",
          "--ignore-scripts",
          `--registry=${registry.url}`,
        ],
        cwd: dir,
        env: { ...bunEnv, BUN_INSTALL_CACHE_DIR: join(dir, ".cache") },
        stdout: "pipe",
        stderr: "pipe",
      });
      const [stdout, stderr, exitCode] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      if (edited) {
        expect(stderr).toContain("lockfile had changes, but lockfile is frozen");
        expect(exitCode).toBe(1);
        expect(await Bun.file(join(dir, "bun.lock")).text()).toBe(initialLock);
      } else {
        expect(stderr).not.toContain("error:");
        expect(requests).toEqual([]);
        // A frozen install that succeeds leaves bun.lock byte-identical, so `floating` stays at 1.0.0.
        expect(await Bun.file(join(dir, "bun.lock")).text()).toBe(initialLock);
        expect(exitCode).toBe(0);
      }
    } finally {
      registry.stop(true);
    }
  });
}

test("frozen text lockfile refreshes workspace prepare scripts without bypassing ignore-scripts", async () => {
  const { registry, requests } = latestRegistry();
  try {
    const dir = tempDirWithFiles("frozen-workspace-prepare", {
      "package.json": JSON.stringify({ name: "root", workspaces: ["packages/*"], trustedDependencies: ["a"] }),
      "packages/a/package.json": JSON.stringify({
        name: "a",
        version: "1.0.0",
        devDependencies: { b: "workspace:*" },
        scripts: { prepare: `${JSON.stringify(bunExe())} prepare.js` },
      }),
      "packages/a/prepare.js": 'require("fs").appendFileSync("prepared.txt", "prepared");',
      "packages/b/package.json": JSON.stringify({ name: "b", version: "1.0.0" }),
    });
    async function install(...flags: string[]) {
      const proc = Bun.spawn({
        cmd: [bunExe(), "install", `--registry=${registry.url}`, ...flags],
        cwd: dir,
        env: { ...bunEnv, BUN_INSTALL_CACHE_DIR: join(dir, ".cache") },
        stdout: "pipe",
        stderr: "pipe",
      });
      const [stdout, stderr, exitCode] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      expect(stdout, stderr).toContain("bun install");
      expect(exitCode).toBe(0);
    }
    const marker = join(dir, "packages/a/prepared.txt");
    await install("--ignore-scripts");
    expect(await Bun.file(marker).exists()).toBe(false);
    await install("--frozen-lockfile");
    expect(await Bun.file(marker).text()).toBe("prepared");
    unlinkSync(marker);
    await install("--frozen-lockfile", "--ignore-scripts");
    expect(await Bun.file(marker).exists()).toBe(false);
    expect(requests).toEqual([]);
  } finally {
    registry.stop(true);
  }
});

test("frozen text lockfile refreshes workspace bins when prepare scripts change", async () => {
  const { registry, requests } = latestRegistry();
  try {
    const workspace = {
      name: "a",
      version: "1.0.0",
      devDependencies: { b: "workspace:*" },
      bin: { "test-cli": "old-cli.js", "aux-cli": "old-cli.js" },
      scripts: { prepare: `${JSON.stringify(bunExe())} prepare.js first` },
    };
    const dir = tempDirWithFiles("frozen-workspace-bin", {
      "package.json": JSON.stringify({
        name: "root",
        workspaces: ["packages/*"],
        dependencies: { a: "workspace:*" },
        trustedDependencies: ["a"],
      }),
      "packages/a/package.json": JSON.stringify(workspace),
      "packages/a/prepare.js": 'require("fs").writeFileSync("prepared.txt", process.argv[2]);',
      "packages/a/old-cli.js": '#!/usr/bin/env bun\nconsole.log("old");',
      "packages/a/new-cli.js": '#!/usr/bin/env bun\nconsole.log("new");',
      "packages/b/package.json": JSON.stringify({ name: "b", version: "1.0.0" }),
    });
    chmodSync(join(dir, "packages/a/old-cli.js"), 0o755);
    chmodSync(join(dir, "packages/a/new-cli.js"), 0o755);
    async function command(...args: string[]) {
      const proc = Bun.spawn({
        cmd: [bunExe(), ...args],
        cwd: dir,
        env: { ...bunEnv, BUN_INSTALL_CACHE_DIR: join(dir, ".cache") },
        stdout: "pipe",
        stderr: "pipe",
      });
      const [stdout, stderr, exitCode] = await Promise.all([
        new Response(proc.stdout).text(),
        new Response(proc.stderr).text(),
        proc.exited,
      ]);
      return { stdout, stderr, exitCode };
    }
    const seed = await command("install", "--ignore-scripts", `--registry=${registry.url}`);
    expect(seed.stdout, seed.stderr).toContain("bun install");
    expect(seed.exitCode).toBe(0);
    const original = await command("run", "--bun", "test-cli");
    expect(original.stdout.trim(), original.stderr).toBe("old");
    expect(original.exitCode).toBe(0);
    workspace.bin["test-cli"] = "new-cli.js";
    workspace.scripts.prepare = `${JSON.stringify(bunExe())} prepare.js second`;
    await Bun.write(join(dir, "packages/a/package.json"), JSON.stringify(workspace));
    const changed = await command("install", "--frozen-lockfile", `--registry=${registry.url}`);
    expect(changed.stdout, changed.stderr).toContain("bun install");
    expect(changed.exitCode).toBe(0);
    expect(await Bun.file(join(dir, "packages/a/prepared.txt")).text()).toBe("second");
    const updated = await command("run", "--bun", "test-cli");
    expect(updated.stdout.trim(), updated.stderr).toBe("new");
    expect(updated.exitCode).toBe(0);
    const unchanged = await command("run", "--bun", "aux-cli");
    expect(unchanged.stdout.trim(), unchanged.stderr).toBe("old");
    expect(unchanged.exitCode).toBe(0);
    expect(requests).toEqual([]);
  } finally {
    registry.stop(true);
  }
});
