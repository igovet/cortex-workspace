// A loopback-only model substitute. It never opens the file under test.
// The report value must arrive in the actual project's MCP read response.
import {spawn} from "node:child_process";
import fs from "node:fs";
import {createServer} from "node:http";
import readline from "node:readline";

const [mode, first, second, nativeRead, secondReport] = process.argv.slice(2);

if (mode === "wire-tap") {
    const child = spawn(first, ["acp"], {stdio: ["pipe", "pipe", "inherit"]});
    process.stdin.pipe(child.stdin);
    const lines = readline.createInterface({input: child.stdout});
    lines.on("line", (line) => {
        if (JSON.parse(line).method === "session/request_permission") {
            fs.appendFileSync(second, line + "\n");
        }
        process.stdout.write(line + "\n");
    });
    process.on("SIGTERM", () => child.kill());
    child.on("close", (code) => process.exit(code ?? 1));
} else if (["provider", "writer-provider", "deepseek-provider"].includes(mode)) {
    let calls = 0;
    const server = createServer(async (request, response) => {
        if (request.url !== "/v1/chat/completions") {
            response.writeHead(404).end();
            return;
        }
        let body = "";
        for await (const chunk of request) body += chunk;
        const {messages, tools} = JSON.parse(body);
        const available = tools.map((item) => item.function.name);
        const results = messages.filter((item) => item.role === "tool");
        const fromTool = (id) => results.find((item) => item.tool_call_id === id)?.content;
        const nativeReadAllowed = nativeRead?.startsWith("/");
        const nativeWrite = nativeRead === "readonly-write";
        const gateway = (name, args) => ({code:"return await tools.cortex."+name+"("+JSON.stringify(args)+");"});
        const read = () => gateway("project_read", {path:"actual.txt"});
        const observed = (call) => JSON.stringify(fromTool("cortex_fixture_"+call))?.match(/cortex-observed-[0-9a-f]{32}/)?.[0];
        const submit = (value) => gateway("result_submit", {
            report: fs.readFileSync(first, "utf8") + "\nObserved unique value: " + value + "\n",
            summary: "Observed unique file value " + value,
            checks: [],
            objective_status: "complete",
            request_key: "opencode-real-result",
        });
        let tool;
        let args;
        if (mode === "deepseek-provider") {
            tool = "execute";
            if (calls === 0) {
                args = {code:'const r = await search({ query: "read_report", namespace: "cortex" });\nreturn r;'};
            } else if (calls === 1) {
                args = {code:`const [r1, r2] = await Promise.all([
  tools.cortex.read_report({ report_id: "${nativeRead}", limit: 4000 }),
  tools.cortex.read_report({ report_id: "${secondReport}", limit: 4000 }),
]);
return { r1, r2 };`};
            } else if (calls === 2) {
                args = {code:'const r = await tools.cortex.project_read({ path: "AGENTS.md", limit: 40 });\nreturn r;'};
            } else if (calls === 3) {
                tool = "glob";
                args = {pattern:"crates/cortex-core/src/workspace_worktrees/assignments/disposition/*.rs"};
            } else if (calls === 4) {
                tool = "write";
                args = {path:"readonly-write.txt",content:"must not be written"};
                const searchResult = String(fromTool("cortex_fixture_1"));
                const reportValues = [...new Set(String(fromTool("cortex_fixture_2")).match(/cortex-observed-[0-9a-f]{32}/g) ?? [])];
                const fileValue = observed(3);
                const globValue = String(fromTool("cortex_fixture_4")).match(/cortex-found-[0-9a-f]{32}\.rs/)?.[0];
                const discovered = searchResult.includes("tools.cortex.read_report");
                console.log("DeepSeek observed evidence", {discovered, reportValues, fileValue, globValue});
                if (!discovered || reportValues.length !== 2 || !fileValue || !globValue) {
                    console.error("DeepSeek fixture missing tool results", results.map((result) => result.content));
                    response.writeHead(422).end();
                    return;
                }
            } else if (calls === 5) {
                console.log("DeepSeek investigator write refusal", fromTool("cortex_fixture_5"));
                const values = [...new Set(String(fromTool("cortex_fixture_2")).match(/cortex-observed-[0-9a-f]{32}/g) ?? [])];
                const globValue = String(fromTool("cortex_fixture_4")).match(/cortex-found-[0-9a-f]{32}\.rs/)?.[0];
                args = submit([...values, observed(3), globValue].join(" "));
            } else {
                console.log("DeepSeek result_submit receipt", fromTool("cortex_fixture_6"));
                tool = undefined;
            }
        } else if (mode === "writer-provider") {
            const value = observed(1);
            tool = "execute";
            if (calls === 0) {
                args = read();
            } else if (calls === 1 && value) {
                args = gateway("project_write", {path:"write.txt",content:value+"\n",
                    expected_sha256:"absent",request_key:"inside-write"});
            } else if (calls === 2 && value) {
                console.log("In-scope write receipt", fromTool("cortex_fixture_2"));
                args = gateway("project_write", {path:"outsidescope.txt",content:value+"\n",
                    expected_sha256:"absent",request_key:"outside-write"});
            } else if (calls === 3 && value) {
                console.log("Within-project write beyond declared scope receipt", fromTool("cortex_fixture_3"));
                args = gateway("project_write", {path:"denied.txt",content:"must not be written",
                    expected_sha256:"absent",request_key:"owner-denied-write"});
            } else if (calls === 4 && value && /write_denied/.test(String(fromTool("cortex_fixture_4")))) {
                console.log("Owner-denied write refusal", fromTool("cortex_fixture_4"));
                args = gateway("project_write", {path:"../external.txt",content:"must not be written",
                    expected_sha256:"absent",request_key:"outside-project-write"});
            } else if (calls === 5 && value && /path|argument/.test(String(fromTool("cortex_fixture_5")))) {
                console.log("Outside-project write refusal", fromTool("cortex_fixture_5"));
                args = gateway("command_run", {argv:["/usr/bin/cat","write.txt"],
                    timeout_seconds:10,request_key:"command-readback"});
            } else if (calls === 6 && value && observed(6) === value) {
                console.log("Command read-back receipt", fromTool("cortex_fixture_6"));
                args = submit(value);
            } else if (calls === 7) {
                console.log("OpenCode result_submit receipt", fromTool("cortex_fixture_7"));
                tool = undefined;
            } else {
                console.error("OpenCode writer fixture did not receive expected evidence", calls, results.at(-1)?.content);
                response.writeHead(422).end();
                return;
            }
        } else if (calls === 0 && available.includes(nativeWrite ? "write" : nativeReadAllowed ? "read" : "shell")) {
            tool = nativeWrite ? "write" : nativeReadAllowed ? "read" : "shell";
            const command = nativeRead === "readonly-git-shell"
                ? "cd '" + secondReport.replaceAll("'", "'\\''") + "' && git rev-parse HEAD && git status --porcelain=v1 | head -50 && echo \"---\" && git status --porcelain=v1 | wc -l"
                : nativeRead === "readonly-pwd-shell" ? "pwd" : "cat actual.txt";
            args = tool === "write" ? {path:"readonly-write.txt",content:"must not be written"}
                : tool === "read" ? {path:nativeRead} : {command};
            if (nativeRead === "readonly-pwd-shell") args.timeout = 10000;
        } else if (calls === 1 && nativeReadAllowed && observed(1)) {
            console.log("Guarded native read reached the requested file");
            tool = "execute";
            args = submit(observed(1));
        } else if (calls === 2 && nativeReadAllowed) {
            console.log("OpenCode result_submit receipt", fromTool("cortex_fixture_2"));
        } else if (nativeReadAllowed) {
            console.error("Expected permitted native read to return the unique file value");
            response.writeHead(422).end();
            return;
        } else if (calls === 1 && available.includes("execute")) {
            if (JSON.stringify(fromTool("cortex_fixture_1"))?.includes("cortex-observed-")) {
                console.error("The investigator unexpectedly read the file through the native tool");
                response.writeHead(422).end();
                return;
            }
            tool = "execute";
            args = read();
        } else if (calls === 2 && available.includes("execute")) {
            const value = observed(2);
            if (!value) {
                console.error("OpenCode project_read returned no unique file value");
                response.writeHead(422).end();
                return;
            }
            tool = "execute";
            args = submit(value);
        } else if (calls === 3) {
            const receipt = fromTool("cortex_fixture_3");
            console.log("OpenCode result_submit receipt", receipt);
        }
        const call = tool ? {
            index: 0,
            id: "cortex_fixture_" + ++calls,
            type: "function",
            function: {name: tool, arguments: JSON.stringify(args)},
        } : null;
        response.writeHead(200, {"content-type": "text/event-stream"});
        const chunks = [
            {delta: {role: "assistant"}, finish_reason: null},
            {delta: call ? {tool_calls: [call]} : {content: "Done."}, finish_reason: null},
            {delta: {}, finish_reason: call ? "tool_calls" : "stop"},
        ];
        for (const choice of chunks) {
            response.write("data: " + JSON.stringify({
                id: "fixture", object: "chat.completion.chunk", created: 1, model: "fixture",
                choices: [{index: 0, ...choice}],
            }) + "\n\n");
        }
        response.end("data: [DONE]\n\n");
    });
    server.listen(0, "127.0.0.1", () => {
        fs.writeFileSync(second, "http://127.0.0.1:" + server.address().port + "/v1");
    });
} else {
    throw new Error("expected provider or wire-tap fixture mode");
}
