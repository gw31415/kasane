import os,pty,time,select,re,json,sys,fcntl,termios,struct
from pathlib import Path
root='/tmp/kasane-query-observation-20260917'
mode=sys.argv[1]; out=Path('/tmp/kasane-observation-'+mode+(('-'+sys.argv[2]) if len(sys.argv)>2 else '')); out.mkdir(exist_ok=True)
queries=['shou','shoukaki','shoukakinaika','shoukakinaikagakkai','shoukakinaikagakkaisenmoni','shoukakinaikagakkaisenmonishiken','shoukakinaikagakkaisenmonishikenmondaishuu','消化器内科学会専門医試験問題集','tou','toukyou','toukyoutochou','toukyoutochoutenboushitsu','toukyoutochoutenboushitsuriyouannai','kou','koutou','koutougakkou','koutougakkousuugaku','koutougakkousuugakumondaishuu','koutougakkousuugakumondaishuukaitou','kensaku','kensakushisutemu','kensakushisutemusekkeisho','kensakushisutemusekkeishokaiteiban','search','search-system','search-system-design']
if len(sys.argv)>3:queries=json.loads(Path(sys.argv[3]).read_text())
ansi=re.compile(r'\x1b\[[0-?]*[ -/]*[@-~]')
pid,fd=pty.fork()
if pid==0:
 os.chdir(root);os.environ['TERM']='xterm-256color';os.environ['KASANE_CLI_MATCH_DETAILS']='1';os.environ['KASANE_CLI_TRACE_PATH']=str(out/'trace.ndjson');os.environ['KASANE_CLI_TRACE_TARGET_PATH']='消化器内科学会専門医試験問題集.pdf'
 command=['/Users/ama/kasane/target/release/kasane']
 if mode=='dict':command+=['--dictionary','/Users/ama/kasane/migemo-compact-dict']
 os.execv(command[0],command)
fcntl.ioctl(fd,termios.TIOCSWINSZ,struct.pack('HHHH',50,200,0,0))
def read(t):
 if select.select([fd],[],[],t)[0]:
  try:return os.read(fd,65536)
  except OSError:return b''
 return b''
def capture(duration):
 end=time.monotonic()+duration;b=b''
 while time.monotonic()<end:b+=read(min(.02,end-time.monotonic()))
 return b
initial=capture(2);(out/'initial.raw').write_bytes(initial)
previous='';records=[]
for q in queries:
 start=time.monotonic()
 if q.startswith(previous):payload=q[len(previous):]
 elif previous.startswith(q):
  payload='';os.write(fd,b'\x7f'*(len(previous)-len(q)))
 else:
  os.write(fd,b'\x15');capture(.08);payload=q
 start=time.monotonic() if payload else start
 if payload:os.write(fd,payload.encode() if len(payload)==1 else b'\x1b[200~'+payload.encode()+b'\x1b[201~')
 buf=b'';last=time.monotonic();first=None
 while time.monotonic()-start<8:
  b=read(.02)
  if b:buf+=b;last=time.monotonic()
  clean=ansi.sub('',buf.decode(errors='replace')).replace('\r','')
  matches=list(re.finditer(r'(?:^|\n)> '+re.escape(q)+r'(?=\n|$)',clean))
  segment=clean[matches[-1].end():] if matches else ''
  done=bool(re.search(r'\d+ matches · 26 files',segment)) or 'error' in segment.lower() or 'exceeded' in segment
  if done and first is None:first=(time.monotonic()-start)*1000
  if done and time.monotonic()-last>.12:break
 rec={'query':q,'first_terminal_status_ms':round(first,2) if first else None,'screen':segment.strip(),'timeout':not done}
 records.append(rec);(out/f'{len(records):02}.raw').write_bytes(buf)
 print(json.dumps(rec,ensure_ascii=False),flush=True);previous=q
os.write(fd,b'\x03');capture(.3);os.waitpid(pid,0);os.close(fd)
(out/'screens.json').write_text(json.dumps(records,ensure_ascii=False,indent=2))
