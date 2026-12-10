// The big-feed gate: the actual Workspace on one very large task (big-feed-data.ts), in WebKitGTK with compositing on, as the
// desktop window runs it. Fails on a main-thread stall over 50 ms, a slow keystroke, or a slow open. Thresholds are in
// big-feed.driver.mjs. `node packages/workspace-ui/test/big-feed.mjs <label> [quick] [turns=N]`
// Evidence goes to the git-ignored .design-evidence/conversation/big-feed/<label>.
import {build} from "vite";
import {createServer} from "node:http";
import {spawn} from "node:child_process";
import {readFile, mkdir} from "node:fs/promises";
import {fileURLToPath} from "node:url";
const root=fileURLToPath(new URL("../../../",import.meta.url));
const label=process.argv[2]??"big-feed";
if(!/^[a-z0-9-]+$/.test(label))throw Error("Use a simple evidence label");
const out=root+".workspace-build/big-feed/"+label;
const shots=root+".design-evidence/conversation/big-feed/"+label;
await mkdir(shots,{recursive:true});
// BIG_FEED_REUSE=1 serves the bundle an earlier run of this label built (to compare two builds back to back on a shared host).
if(!process.env.BIG_FEED_REUSE)await build({configFile:root+"packages/workspace-ui/vite.config.ts",root:root+"packages/workspace-ui",logLevel:"error",build:{outDir:out+"/bundle",emptyOutDir:true,...(process.env.BIG_FEED_UNMINIFIED?{minify:false}:{}),rollupOptions:{input:root+"packages/workspace-ui/test/big-feed.html"}}});
const server=createServer(async(req,res)=>{
 try {
  const path=new URL(req.url,"http://localhost").pathname;
  if(path.includes(".."))throw Error("Invalid path");
  const body=await readFile(out+"/bundle"+(path.startsWith("/assets/")?path:"/test/big-feed.html"));
  res.setHeader("Content-Type",path.endsWith(".js")?"text/javascript":path.endsWith(".css")?"text/css":"text/html");
  res.end(body);
 } catch {res.writeHead(404);res.end();}
});
try {
 await new Promise(resolve=>server.listen(0,"127.0.0.1",resolve));
 const url="http://127.0.0.1:"+server.address().port+"/";
 const child=spawn("timeout",["--kill-after=5","900","docker","run","--rm","-i","--network","host","--user",process.getuid()+":"+process.getgid(),"-e","HOME=/tmp","-e","BIG_FEED_SIZE="+(process.env.BIG_FEED_SIZE??"1440x900"),"-e","BIG_FEED_KNOWN="+(process.env.BIG_FEED_KNOWN??"{}"),"-v",shots+":/evidence","-v",fileURLToPath(new URL(".",import.meta.url))+":/driver:ro",(process.env.CW_RENDERED_IMAGE??"cortex-workspace-rendered:ubuntu26.04"),"node","/driver/big-feed.driver.mjs",url,label,...process.argv.slice(3)],{stdio:"inherit"});
 process.exitCode=await new Promise((resolve,reject)=>{child.on("error",reject);child.on("exit",code=>resolve(code??1));});
}finally{await new Promise(resolve=>server.close(resolve));}
