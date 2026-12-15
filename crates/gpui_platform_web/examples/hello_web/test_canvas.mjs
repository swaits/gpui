// With the hello_web gallery served by Trunk: node test_canvas.mjs http://127.0.0.1:8080
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const origin = new URL(process.argv[2] ?? "http://127.0.0.1:8080").origin;
const chrome = process.env.CHROME ??
    (process.platform === "darwin" ? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" : "chromium");
const output = process.env.GPUI_BROWSER_OUTPUT ??
    path.join(path.dirname(fileURLToPath(import.meta.url)), "target", "canvas-test", String(Date.now()));
fs.mkdirSync(output, { recursive: true });
const log = fs.openSync(path.join(output, "chrome.log"), "w");
// Use the same Vulkan driver for Dawn and ANGLE so Chrome can composite WebGPU swap chains.
const browser = spawn(chrome, [
    "--force-device-scale-factor=2", "--ozone-platform=x11", "--mute-audio", "--no-first-run", "--no-default-browser-check",
    "--use-vulkan=swiftshader", "--use-angle=swiftshader", "--enable-unsafe-swiftshader", "--disable-vulkan-surface", "--enable-features=Vulkan", "--enable-unsafe-webgpu", "--use-webgpu-adapter=swiftshader", "--force-color-profile=srgb",
    "--remote-debugging-port=0", `--user-data-dir=${path.join(output, "profile")}`, "about:blank",
], { stdio: ["ignore", log, log] });
let socket;
// Retries a bounded number of times; callers assert on the result.
const poll = async check => {
    for (let attempt = 0; attempt < 100; attempt++) {
        if (await check()) return true;
        await new Promise(resolve => setTimeout(resolve, 100));
    }
    return false;
};
// Logical sample points for the layout in canvas_test.rs, and their RGB given the clear colour.
const points = [[50, 50], [200, 175], [200, 250], [275, 150], [350, 150], [140, 140]];
const background = [32, 32, 32], red = [255, 0, 0], yellow = [255, 255, 0];
const expected = clear => [background, red, clear, clear, background, yellow];

try {
    const portFile = path.join(output, "profile", "DevToolsActivePort");
    assert.ok(await poll(() => {
        assert.equal(browser.exitCode, null, `Chrome exited; see ${output}/chrome.log`);
        return fs.existsSync(portFile);
    }), "Chrome did not start");
    const port = fs.readFileSync(portFile, "utf8").split("\n")[0];
    const pages = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
    socket = new WebSocket(pages.find(page => page.type === "page").webSocketDebuggerUrl);
    await new Promise((onopen, onerror) => Object.assign(socket, { onopen, onerror }));
    let nextId = 0;
    const pending = new Map(), errors = [], messages = [];
    socket.addEventListener("message", ({ data }) => {
        const { id, method, params, result, error } = JSON.parse(data);
        if (id) {
            pending.get(id)?.[error ? 1 : 0](error ? new Error(JSON.stringify(error)) : result);
            pending.delete(id);
        } else if (method === "Runtime.exceptionThrown") {
            errors.push(params);
        } else if (method === "Runtime.consoleAPICalled") {
            if (params.type === "error") errors.push(params);
            messages.push(params.args.map(arg => arg.value ?? arg.description).join(" "));
            if (messages.at(-1).includes("canvas frame") || messages.length <= 12 || params.type === "error") console.log(messages.at(-1));
        }
    });
    const call = (method, params = {}) => new Promise((resolve, reject) => {
        const id = ++nextId;
        setTimeout(() => reject(new Error(`Timed out: ${method}`)), 30_000).unref();
        pending.set(id, [resolve, reject]);
        socket.send(JSON.stringify({ id, method, params }));
    });
    const evaluate = async expression => {
        const result = await call("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
        assert.equal(result.exceptionDetails, undefined, JSON.stringify(result.exceptionDetails));
        return result.result.value;
    };
    // Waits for device pixels of the composited screenshot, decoded by the page, to match exactly.
    const expectPixels = async (name, clear) => {
        let actual;
        await poll(async () => {
            assert.deepEqual(errors, [], `${name}: browser reported errors`);
            const { data } = await call("Page.captureScreenshot", { format: "png" });
            fs.writeFileSync(path.join(output, `${name}.png`), Buffer.from(data, "base64"));
            actual = await evaluate(`(async () => {
                const blob = await (await fetch("data:image/png;base64,${data}")).blob();
                const image = await createImageBitmap(blob, { colorSpaceConversion: "none" });
                const context = new OffscreenCanvas(image.width, image.height).getContext("2d");
                context.drawImage(image, 0, 0);
                return ${JSON.stringify(points)}.map(([x, y]) =>
                    [...context.getImageData(x * 2, y * 2, 1, 1).data.slice(0, 3)]);
            })()`);
            return JSON.stringify(actual) === JSON.stringify(expected(clear));
        });
        console.log(name, await evaluate(`[devicePixelRatio,innerWidth,innerHeight,...Array.from(document.querySelectorAll("canvas"), c => [c.width,c.height,c.clientWidth,c.clientHeight])]`));
        assert.deepEqual(actual, expected(clear), `${name}: wrong pixels; see ${output}`);
    };
    const frames = () => messages.filter(message => message.includes("canvas frame "));
    await call("Runtime.enable");
    await call("Page.enable");
    await call("Emulation.setDeviceMetricsOverride", { width: 500, height: 400, deviceScaleFactor: 2, mobile: false });
    for (const [name, webgl, selected] of [["WebGl", true, "Gl"], ["WebGpu", false, "BrowserWebGpu"]]) {
        await call("Page.navigate", { url: "about:blank" });
        messages.length = 0;
        await call("Page.navigate", { url: origin });
        const loaded = `location.origin === ${JSON.stringify(origin)} && document.readyState === "complete"`;
        assert.ok(await poll(() => evaluate(loaded)), "Page did not load");
        await evaluate(`(async () => {
            if (!crossOriginIsolated) throw new Error("Shared-memory isolation headers are required");
            document.getElementById("gallery").remove();
            const fixture = await import("/canvas-test.js");
            await fixture.default();
            fixture.run_canvas_test(${webgl});
        })()`);

        await expectPixels(`${name}-before`, [0, 0, 255]);
        assert.ok(messages.some(message => message.includes(`requested=${name}, selected=${selected},`)),
            `${name}: backend not confirmed: ${messages.join("\n")}`);
        assert.ok(frames()[0]?.endsWith("canvas frame 600x400 scale=2 new=true"), frames()[0]);
        for (const type of ["mouseMoved", "mousePressed", "mouseReleased"]) {
            await call("Input.dispatchMouseEvent", { type, x: 275, y: 250, button: "left", clickCount: 1 });
        }
        await expectPixels(`${name}-after`, [0, 255, 0]);
        // Same id and size: the target is kept across the repaint.
        assert.ok(frames().at(-1).endsWith("canvas frame 600x400 scale=2 new=false"), frames().at(-1));
        console.log(`PASS: wgpu_canvas pixels and click on ${selected}`);
    }
    console.log(`Canvas checks passed: ${output}`);
} finally {
    socket?.close();
    browser.kill();
    fs.closeSync(log);
}
