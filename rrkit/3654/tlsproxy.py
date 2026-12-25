# argv: address port cert key backend-file; cert plain.pem means a listener without TLS. Logs what the client puts on the wire.
import socket, ssl, sys, threading
addr,port,cert,key,back=sys.argv[1],int(sys.argv[2]),*sys.argv[3:6]
plain=cert=='plain.pem'
ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
if not plain: ctx.load_cert_chain(cert,key)
sni=[]; ctx.sni_callback=lambda s,n,c: sni.append(n)
def pump(a,b):
    try:
        while (d:=a.recv(65536)): b.sendall(d)
    except OSError: pass
    try: b.shutdown(socket.SHUT_WR)
    except OSError: pass
def serve(c):
    first=c.recv(1,socket.MSG_PEEK)
    if plain:
        d=c.recv(65536); print('WIRE plain listener got first_byte=0x%s, readable path=%s token=%s'%(first.hex(),b'123456789012345678' in d,b'token' in d),flush=True); c.close(); return
    try: t=ctx.wrap_socket(c,server_side=True)
    except Exception as e: print("WIRE first_byte=0x%s sni=%s tls_failed=%s"%(first.hex(),sni[-1:],e),flush=True); return
    b=b""
    while b"\r\n\r\n" not in b:
        d=t.recv(4096)
        if not d: print("WIRE tls_ok then closed, no request",flush=True); return
        b+=d
    lines=b.split(b"\r\n"); host=[l for l in lines if l.lower().startswith(b"host:")]
    print("WIRE first_byte=0x%s %s sni=%s %r %r"%(first.hex(),t.version(),sni[-1:],lines[0].decode(),host),flush=True)
    s=socket.create_connection(("127.0.0.1",int(open(back).read()))); s.sendall(b)
    threading.Thread(target=pump,args=(t,s),daemon=True).start(); pump(s,t)
l=socket.create_server((addr,port)); print("listening",port,flush=True)
while True: threading.Thread(target=serve,args=(l.accept()[0],),daemon=True).start()
