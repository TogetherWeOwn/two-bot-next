import { spawn } from "node:child_process";
import { createServer } from "node:http";

let player;
createServer(async (request, response) => {
  let body = "";
  for await (const chunk of request) body += chunk;
  if (request.url === "/stop") {
    player?.kill("SIGKILL");
    return response.end();
  }
  const { name, env } = JSON.parse(body);
  player = spawn(`/bin-under-test/${name}`, { env, stdio: ["ignore", "pipe", "inherit"] });
  let log = "";
  player.stdout.on("data", (chunk) => { log += chunk; });
  player.on("close", (code, signal) => response.end(JSON.stringify({ code, signal, log })));
}).listen(9000, "127.0.0.1", () => console.log("ready"));
