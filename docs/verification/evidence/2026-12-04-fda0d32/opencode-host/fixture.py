import http.server
import json
import os
from pathlib import Path
import queue
import secrets
import subprocess
import tempfile
import threading
import time
import uuid

code="OCQA-"+secrets.token_hex(7).upper()
keys=[code,"OCQA-"+secrets.token_hex(7).upper(),"RECALL-"+secrets.token_hex(4).upper()]
responses=[keys[0],keys[1],code]
prompts=[
 f"Reply only {keys[0]} in plain text. Remember this code for later.",
 f"Reply only {keys[1]} in plain text, and retain the earlier code.",
 f"{keys[2]}: return the exact code from the first turn, and no other text.",
]
ledger=[]
class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version="HTTP/1.1"
    def log_message(self,*_):
        pass
    def fail(self,status=400):
        self.send_response(status); self.send_header("Content-Length","0"); self.end_headers()
    def do_POST(self):
        if self.path!="/v1/chat/completions":
            return self.fail(404)
        length=int(self.headers.get("Content-Length","0"))
        if not 0<length<=1_048_576:
            return self.fail()
        req=json.loads(self.rfile.read(length))
        messages=req.get("messages",[])
        latest=next((m for m in reversed(messages) if m.get("role")=="user"),{})
        wire=json.dumps(latest.get("content",""))
        role_present=any(m.get("role") in {"system","developer"} for m in messages)
        i=next((i for i,key in enumerate(keys) if key in wire),None)
        if i is None or req.get("model")!="fixture-model" or not req.get("stream"):
            ledger.append({"admitted":False,"reason":"unselected_or_auxiliary_request"})
            return self.fail()
        prior=any(code in json.dumps(m.get("content","")) for m in messages[:-1])
        ledger.append({"admitted":True,"turn":i+1,"system_or_developer_seen":role_present,
                       "message_count":len(messages),"prior_marker_in_client_history":prior,"streaming":True})
        rid="fixture-"+uuid.uuid4().hex
        def chunk(delta,finish=None):
            return {"id":rid,"object":"chat.completion.chunk","created":1700000000,
                    "model":"fixture-model","choices":[{"index":0,"delta":delta,"finish_reason":finish}]}
        response=responses[i]
        events=[chunk({"role":"assistant"}),chunk({"content":response[:6]}),chunk({"content":response[6:]}),chunk({},"stop")]
        frames=("".join("data: "+json.dumps(v)+"\n\n" for v in events)+"data: [DONE]\n\n").encode()
        self.send_response(200);self.send_header("Content-Type","text/event-stream")
        self.send_header("Content-Length",str(len(frames)));self.end_headers();self.wfile.write(frames)
    def do_GET(self):
        return self.fail(404)

def reader(pipe,q):
    for raw in pipe:
        try:q.put(json.loads(raw))
        except ValueError:q.put({"invalid_frame":True})
    q.put({"closed":True})

def main():
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="opencode-local-fixture-") as tmp:
            root=Path(tmp); work=root/"work";work.mkdir()
            config={
                "model":"qa/fixture-model",
                "update":"disable",
                "providers":{"qa":{"name":"Isolated fixture","env":["QA_FIXTURE_KEY"],"package":"@opencode/ai/providers/openai-compatible",
                    "settings":{"baseURL":f"http://127.0.0.1:{server.server_port}/v1","timeout":15000,"encoding":"none"},
                    "models":{"fixture-model":{"name":"Fixture","capabilities":{"tools":False},"limit":{"context":16000,"output":512}}}}},
                "agents":{"title":{"disabled":True},"summary":{"disabled":True}},
                "policies":[{"action":"provider.use","resource":"*","effect":"deny"},
                            {"action":"provider.use","resource":"qa","effect":"allow"},
                            {"action":"tool.use","resource":"*","effect":"deny"}]
            }
            (work/"opencode.json").write_text(json.dumps(config))
            env={"PATH":"/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin","HOME":tmp,"TMPDIR":tmp,
                 "XDG_CONFIG_HOME":str(root/"config"),"XDG_DATA_HOME":str(root/"data"),"XDG_STATE_HOME":str(root/"state"),
                 "XDG_CACHE_HOME":str(root/"cache"),"QA_FIXTURE_KEY":"disposable-offline-fixture","CI":"1",
                 "HTTP_PROXY":"http://127.0.0.1:1","HTTPS_PROXY":"http://127.0.0.1:1","ALL_PROXY":"http://127.0.0.1:1",
                 "NO_PROXY":"127.0.0.1,localhost"}
            process=subprocess.Popen(["/opt/homebrew/bin/opencode","acp"],cwd=work,env=env,stdin=subprocess.PIPE,
              stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True)
            incoming=queue.Queue()
            threading.Thread(target=reader,args=(process.stdout,incoming),daemon=True).start()
            def rpc(n,method,params):
                process.stdin.write(json.dumps({"jsonrpc":"2.0","id":n,"method":method,"params":params})+"\n")
                process.stdin.flush()
                chunks=[]
                deadline=time.monotonic()+45
                while time.monotonic()<deadline:
                    try: msg=incoming.get(timeout=max(.05,deadline-time.monotonic()))
                    except queue.Empty: return None,chunks,"client_deadline"
                    if msg.get("closed") or msg.get("invalid_frame"):return None,chunks,"acp_closed_or_invalid"
                    if msg.get("method")=="session/update":
                        update=msg.get("params",{}).get("update",{})
                        if update.get("sessionUpdate")=="agent_message_chunk":
                            content=update.get("content",{})
                            if content.get("type")=="text": chunks.append(content.get("text",""))
                    if "method" in msg and "id" in msg:
                        process.stdin.write(json.dumps({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported in offline fixture"}})+"\n")
                        process.stdin.flush()
                    if msg.get("id")==n and "method" not in msg:
                        if "error" in msg:
                            return None,chunks,"acp_rpc_error_"+str(msg["error"].get("code"))
                        return msg.get("result"),chunks,None
                return None,chunks,"client_deadline"
            result={"version":subprocess.check_output(["/opt/homebrew/bin/opencode","--version"],text=True).strip(),
                    "evidence_kind":"credential_free_offline_fixture","calls":[],"provider_requests":0}
            try:
                initial,_,error=rpc(1,"initialize",{"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"chat-gateway-qa","version":"1"}})
                result["initialize"]=error or "pass"
                if error is None:
                    session,_,error=rpc(2,"session/new",{"cwd":str(work),"mcpServers":[]})
                    result["session_new"]=error or "pass"
                if error is None:
                    for i,prompt in enumerate(prompts):
                        reply,parts,error=rpc(i+3,"session/prompt",{"sessionId":session["sessionId"],"prompt":[{"type":"text","text":prompt}]})
                        result["calls"].append({"turn":i+1,"same_process_alive":process.poll() is None,
                          "stop_reason":reply.get("stopReason") if isinstance(reply,dict) else None,
                          "matched":("".join(parts).strip()==responses[i]),"acp_error":error})
                        if error:break
                result["http_metadata"]=ledger
                result["status"]="pass" if len(result["calls"])==3 and all(row["matched"] and row["stop_reason"]=="end_turn" for row in result["calls"]) else "fail"
                print(json.dumps(result))
            finally:
                process.stdin.close()
                try:process.wait(timeout=4)
                except subprocess.TimeoutExpired:
                    process.terminate()
                    try:process.wait(timeout=4)
                    except subprocess.TimeoutExpired:process.kill();process.wait()
    finally:
        server.shutdown();server.server_close()
main()
