import json, random, sys
random.seed(3654)
M=2**64
hosts=["c-1.discord.media","sweetwater-12345.discord.media","a.discord.media","discord.media",".discord.media","a.b.discord.media","a_b.discord.media","voice.example","evil.example","c-1.discord.media.evil.example","127.0.0.1","localhost","[::1]","u@c-1.discord.media","C-1.discord.media","c-1.discord.media.","", "a"*63+".discord.media","a"*64+".discord.media"]
ports=[None,"","0","1","80","443","0443","00443","2048","65535","65536","+443","-1","443 "," 443","443:443","x","４４３"]
ids=[None,"","0","00","1","9","01","123456789012345678","0123456789012345678",str(M-1),str(M),str(M*10),"9"*19,"9"*20,"9"*40,"+1","-1","1 "," 1","1\n","1\r\nX: y","1/","1/2","/1","../1","1?v=4","1#x","1%20","%31","1.0","1e3","0x1","１２３","١","1:2","1@evil.example","x"]
rows=[]
for h in hosts:
    for p in ports:
        for i in ids:
            rows.append(h+("" if p is None else ":"+p)+("" if i is None else "/"+i))
alpha="0123456789/:?#%.@+- \n\tabcx"
for _ in range(100000):
    base="c-1.discord.media:"+random.choice(["443","2048","1"])+"/"+str(random.randrange(1,M))
    s=list(base)
    for _ in range(random.randrange(0,3)):
        k=random.randrange(17,len(s)+1)
        r=random.random()
        if r<.4: s.insert(k,random.choice(alpha))
        elif r<.7 and k<len(s): s[k]=random.choice(alpha)
        elif k<len(s): del s[k]
    rows.append("".join(s))
rows+=[r.split("/")[0] for r in rows]
for r in dict.fromkeys(rows): print(json.dumps(r))
