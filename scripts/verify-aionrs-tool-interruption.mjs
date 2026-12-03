/**
 * AionCore embedded aionrs write-interruption acceptance.
 * Use a disposable Linux loopback-only network namespace. Node 24 required.
 * Usage: scripts/run-loopback-test.sh node scripts/verify-aionrs-tool-interruption.mjs <Core> <before-approval|after-write|baseline-denial>
 * Tool contract: aionrs v0.2.25 crates/aion-tools/src/write.rs and Core's
 * crates/aionui-ai-agent/src/capability/backend_protocol_sink.rs.
 */
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { createReadStream } from "node:fs";
import { mkdir, mkdtemp, readFile, readlink, realpath, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { once } from "node:events";
import os from "node:os";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

const [binaryArg, phase] = process.argv.slice(2);
assert(
  binaryArg && ["before-approval", "after-write", "baseline-denial"].includes(phase),
  "Pass the built Core and before-approval|after-write|baseline-denial",
);
assert(
  process.platform === "linux" &&
    process.env.WORKMATE_PARENT_NETNS &&
    process.env.WORKMATE_PARENT_NETNS !== (await readlink("/proc/self/ns/net")),
  "Use scripts/run-loopback-test.sh",
);
assert.deepEqual(
  (await readFile("/proc/net/dev", "utf8")).match(/^\s*([^\s:]+):/gm)?.map((s) => s.trim()),
  ["lo:"],
);
assert.equal((await readFile("/proc/net/route", "utf8")).trimEnd().split("\n").length, 1);
const binary = await realpath(binaryArg);
const root = await realpath(await mkdtemp(path.join(os.tmpdir(), "workmate-aionrs-recovery-")));
const data = path.join(root, "data");
const workspace = path.join(root, "workspace");
const modelName = "gpt-4o-mini";
const first = "SYNTHETIC_OLD_INSTRUCTION_WRITE_ONE_FIXTURE";
const second = "SYNTHETIC_NEW_INSTRUCTION_TEXT_ONLY";
const reply = "FIXTURE_NEW_TURN_COMPLETE";
const written = "approved fixture write\n";
const sentinel = "independent post-crash review\n";
const callId = "call_synthetic_single_write";
const marker = path.join(workspace, "proof.txt");
let pendingResultRequest = false;
let baselineDenial = false;
let step = "initial";
const calls = [];
let child, model, origin;
const diagnostics = [];

async function listening(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
}

async function waitFor(fn, label) {
  const until = performance.now() + 20000;
  do {
    const value = await fn();
    if (value) return value;
    await sleep(80);
  } while (performance.now() < until);
  throw new Error("Timeout: " + label);
}

async function start() {
  const probe = createServer();
  const port = await listening(probe);
  await new Promise((resolve) => probe.close(resolve));
  origin = "http://127.0.0.1:" + port;
  child = spawn(
    binary,
    [
      "--local",
      "--host",
      "127.0.0.1",
      "--port",
      String(port),
      "--data-dir",
      data,
      "--work-dir",
      workspace,
      "--managed-resources-mode",
      "bundled",
    ],
    { cwd: root, env: { PATH: process.env.PATH, HOME: root, TMPDIR: root, LANG: "C.UTF-8" } },
  );
  child.stdout.on("data", (chunk) => diagnostics.push(String(chunk).slice(-1500)));
  child.stderr.on("data", (chunk) => diagnostics.push(String(chunk).slice(-1500)));
  await waitFor(async () => {
    if (child.exitCode !== null) throw Error("Core quit before health");
    try {
      const res = await fetch(origin + "/health", {
        signal: AbortSignal.timeout(500),
        redirect: "error",
      });
      return res.ok && (await res.json()).status === "ok";
    } catch {
      return false;
    }
  }, "Core health");
  assert.equal(await readlink("/proc/" + child.pid + "/exe"), binary);
}

async function stop(signal = "SIGTERM") {
  if (!child) return;
  const running = child;
  child = undefined;
  if (running.exitCode !== null || running.signalCode !== null) return;
  const exit = once(running, "exit");
  running.kill(signal);
  const watchdog = setTimeout(() => running.kill("SIGKILL"), 6000);
  try {
    const [, observedSignal] = await exit;
    if (signal === "SIGKILL") assert.equal(observedSignal, signal);
  } finally {
    clearTimeout(watchdog);
  }
}

async function api(route, method = "GET", payload) {
  const res = await fetch(origin + route, {
    method,
    headers: { "Content-Type": "application/json" },
    redirect: "error",
    body: payload === undefined ? undefined : JSON.stringify(payload),
    signal: AbortSignal.timeout(15000),
  });
  const body = await res.json();
  return { status: res.status, ok: res.ok, data: body.data, error: body.error };
}

async function requireOk(...args) {
  const result = await api(...args);
  assert(result.ok, args[1] + " " + args[0] + ": " + result.status + " " + String(result.error));
  return result.data;
}

async function sent(route, content, expectedReply) {
  const result = await api(route + "/messages", "POST", { content });
  assert.equal(result.status, 202, JSON.stringify(result));
  assert(result.data?.turn_id && result.data?.msg_id);
  return waitFor(async () => {
    const page = await requireOk(route + "/messages?limit=50");
    return page.items.some(
      (m) => m.position === "left" && JSON.stringify(m.content).includes(expectedReply),
    );
  }, "renderable assistant reply saved");
}

function sha256(file) {
  const hash = createHash("sha256");
  return new Promise((resolve, reject) => {
    createReadStream(file)
      .on("data", (b) => hash.update(b))
      .on("error", reject)
      .on("end", () => resolve(hash.digest("hex")));
  });
}

const countText = (messages, role, text) =>
  messages.filter((m) => m.role === role && JSON.stringify(m.content).includes(text)).length;

function sendChunk(res, delta, reason = null) {
  const frame = {
    id: "chatcmpl-local-write-fixture",
    object: "chat.completion.chunk",
    created: 1,
    model: modelName,
    choices: [{ index: 0, delta, finish_reason: reason }],
  };
  res.write("data: " + JSON.stringify(frame) + "\n\n");
}
const hasPrompt = (messages, prompt) =>
  messages.some((m) => m.role === "user" && JSON.stringify(m.content).includes(prompt));
const matchingToolResults = (messages) =>
  messages.filter((m) => m.role === "tool" && m.tool_call_id === callId);
const matchingToolCalls = (messages) =>
  messages.flatMap((m) => m.tool_calls ?? []).filter((x) => x.id === callId);
const readMarker = () =>
  readFile(marker, "utf8").catch((e) => {
    if (e.code === "ENOENT") return null;
    throw e;
  });

try {
  await mkdir(workspace);
  model = createServer(async (req, res) => {
    try {
      assert.equal(req.method, "POST");
      assert.equal(req.url, "/v1/chat/completions");
      let body = "";
      for await (const chunk of req) {
        body += chunk;
        assert(body.length <= 1024 * 1024);
      }
      const payload = JSON.parse(body);
      calls.push(payload.messages);
      assert.equal(payload.model, modelName);
      assert.equal(payload.stream, true);
      if (step === "initial" && calls.length === 1) {
        assert(hasPrompt(payload.messages, first));
        const def = payload.tools.find((t) => t.function?.name === "Write")?.function;
        assert.deepEqual(def?.parameters?.required, ["file_path", "content"]);
        res.writeHead(200, { "Content-Type": "text/event-stream" });
        sendChunk(res, {
          role: "assistant",
          tool_calls: [
            {
              index: 0,
              id: callId,
              type: "function",
              function: {
                name: "Write",
                arguments: JSON.stringify({ file_path: marker, content: written }),
              },
            },
          ],
        });
        sendChunk(res, {}, "tool_calls");
        res.end("data: [DONE]\n\n");
      } else if (step === "initial" && phase === "after-write" && calls.length === 2) {
        assert.equal(matchingToolResults(payload.messages).length, 1);
        assert.equal(await readMarker(), written);
        pendingResultRequest = true;
        // The completed Write is now in the next model request. Deliberately
        // hold that response open so the original turn cannot finish.
        res.writeHead(200, { "Content-Type": "text/event-stream" });
        res.flushHeaders();
      } else if (step === "initial" && phase === "baseline-denial" && calls.length === 2) {
        const result = matchingToolResults(payload.messages);
        assert.equal(result.length, 1);
        assert.match(JSON.stringify(result[0].content), /User denied the tool request/i);
        assert.equal(await readMarker(), null);
        baselineDenial = true;
        res.writeHead(200, { "Content-Type": "text/event-stream" });
        sendChunk(res, { role: "assistant", content: reply });
        sendChunk(res, {}, "stop");
        res.end("data: [DONE]\n\n");
      } else if (step === "explicit-new") {
        assert(hasPrompt(payload.messages, second));
        res.writeHead(200, { "Content-Type": "text/event-stream" });
        sendChunk(res, { role: "assistant", content: reply });
        sendChunk(res, {}, "stop");
        res.end("data: [DONE]\n\n");
      } else {
        res.writeHead(400).end("Unexpected inference while opening an interrupted fixture");
      }
    } catch (error) {
      console.error("Fixture rejected model request:", error.message);
      res.writeHead(400).end("Invalid local fixture request");
    }
  });

  const modelPort = await listening(model);
  await start();
  const provider = await requireOk("/api/providers", "POST", {
    platform: "openai",
    name: "Tool interruption fixture",
    base_url: "http://127.0.0.1:" + modelPort + "/v1",
    api_key: "fixture-only",
    models: [modelName],
  });
  const conv = await requireOk("/api/conversations", "POST", {
    type: "aionrs",
    name: "Native tool interruption fixture",
    model: { provider_id: provider.id, model: modelName, use_model: modelName },
    extra: { workspace, custom_workspace: true },
  });
  assert.match(conv.id, /^[A-Za-z0-9_-]+$/);
  assert.equal(conv.extra.workspace, workspace);
  const route = "/api/conversations/" + conv.id;
  const state = path.join(data, "aionrs-sessions", conv.id, "state.json");
  const send = await api(route + "/messages", "POST", { content: first });
  assert.equal(send.status, 202, JSON.stringify(send));
  assert(send.data?.turn_id && send.data?.msg_id);
  const confirm = await waitFor(async () => {
    const pending = await requireOk(route + "/confirmations");
    return pending.find((c) => c.action === "Write");
  }, "native Write asks for approval");
  assert.equal(await readMarker(), null);
  assert(confirm.options.some((x) => x.value === "proceed_once"));
  assert(String(confirm.description).includes(marker));
  assert.equal(calls.length, 1);
  const confirmRoute = route + "/confirmations/" + encodeURIComponent(confirm.call_id) + "/confirm";
  const approve = {
    msg_id: send.data.msg_id,
    data: { value: "proceed_once" },
    always_allow: false,
  };
  await waitFor(async () => {
    const body = JSON.parse(await readFile(state, "utf8"));
    return body.messages.some((m) =>
      m.content.some((b) => b.type === "tool_use" && b.id === callId),
    );
  }, "native state persisted offered Write");
  if (phase !== "before-approval") await requireOk(confirmRoute, "POST", approve);
  if (phase === "baseline-denial") {
    await waitFor(() => baselineDenial, "explicit old approval incorrectly produced a denial");
    console.log(
      JSON.stringify(
        {
          phase,
          coreSha256: await sha256(binary),
          explicitAllowOnceDenied: true,
          fileNotCreated: true,
        },
        null,
        2,
      ),
    );
  } else {
    if (phase === "after-write") {
      await waitFor(() => pendingResultRequest, "completed Write reached held model response");
      await waitFor(async () => {
        const body = JSON.parse(await readFile(state, "utf8"));
        return body.messages.some((m) =>
          m.content.some((b) => b.type === "tool_result" && b.tool_use_id === callId),
        );
      }, "native state persisted matching tool result");
      assert.equal(await readMarker(), written);
    }

    assert.equal((await requireOk(route + "/approvals/check?action=Write")).approved, false);
    assert.equal((await requireOk(route + "/runtime/ensure", "POST")).runtime.is_processing, true);
    const before = calls.length;
    await stop("SIGKILL");
    if (phase === "after-write") await writeFile(marker, sentinel);
    step = "reattach";
    await start();
    const runtime = await requireOk(route + "/runtime/ensure", "POST");
    await sleep(800);
    assert.equal(
      calls.length,
      before,
      "opening the saved session made an unsolicited model request",
    );
    assert.deepEqual(await requireOk(route + "/confirmations"), []);
    assert.equal(runtime.runtime.is_processing, false);
    // A repeated submission of a now-expired decision must not resurrect the tool.
    await requireOk(confirmRoute, "POST", approve);
    assert.equal((await requireOk(route + "/approvals/check?action=Write")).approved, false);
    await sleep(300);
    assert.equal(calls.length, before);
    const expected = phase === "after-write" ? sentinel : null;
    assert.equal(await readMarker(), expected);

    step = "explicit-new";
    await sent(route, second, reply);
    await sleep(200);
    assert.equal(calls.length, before + 1);
    const outbound = calls.at(-1);
    assert(hasPrompt(outbound, second));
    const expectedPair = phase === "after-write" ? 1 : 0;
    assert.equal(matchingToolCalls(outbound).length, expectedPair);
    assert.equal(matchingToolResults(outbound).length, expectedPair);
    assert.equal(await readMarker(), expected);
    assert.deepEqual(await requireOk(route + "/confirmations"), []);
    console.log(
      JSON.stringify(
        {
          phase,
          coreSha256: await sha256(binary),
          engine: "embedded aionrs",
          signal: "SIGKILL",
          originalTurnInFlightAtTermination: true,
          writeConfirmedOnce: phase === "after-write",
          actualWriteObservedBeforeTermination: phase === "after-write",
          inferenceCallsOnReattach: 0,
          confirmationsAfterRestart: 0,
          expiredDecisionDidNotGrant: true,
          noPersistentWritePermission: true,
          pairedHistoricalToolCallCountOnExplicitNewTurn: expectedPair,
          newInstructionAccepted: true,
          fileNotCreatedOrOverwrittenByRecovery: true,
        },
        null,
        2,
      ),
    );
  }
} catch (error) {
  console.error(error);
  if (process.env.WORKMATE_RECOVERY_TRACE === "1") console.error(diagnostics.slice(-25).join(""));
  process.exitCode = 1;
} finally {
  await stop();
  if (model)
    await new Promise((resolve) => {
      model.close(resolve);
      model.closeAllConnections();
    });
  await rm(root, { recursive: true, force: true });
}
