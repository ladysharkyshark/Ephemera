#!/usr/bin/env python3
"""Disposable Linux test harness. Requires FFmpeg, GStreamer playbin3, GI and decoders."""
import gi, http.server, os, subprocess, tempfile, threading, time
from pathlib import Path
from xml.etree import ElementTree as ET
gi.require_version("Gst","1.0")
from gi.repository import Gst
# All requests in this test go to the loopback fixture server.
for k in ("http_proxy","HTTP_PROXY","https_proxy","HTTPS_PROXY","ALL_PROXY","all_proxy"): os.environ.pop(k,None)
Gst.init(None)
print(Gst.version_string(),flush=True)
tmp=tempfile.TemporaryDirectory()
os.chdir(tmp.name)
class Handler(http.server.SimpleHTTPRequestHandler):
    extensions_map={".mpd":"application/dash+xml",".m3u8":"application/vnd.apple.mpegurl",".m4s":"video/iso.segment"}
    def log_message(self,*args): pass
server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
threading.Thread(target=server.serve_forever,daemon=True).start()
for i in range(2):
    for key,codec in [('h','libx264 -crf 8 -bf 0'),('a','libaom-av1 -cpu-used 8 -threads 2')]:
        name=f'{key}{i}'
        subprocess.run(['ffmpeg','-v','error','-f','lavfi','-i','testsrc2=s=320x180:r=25:d=4',
            '-vf',f"geq=lum='if(lt(X,64)*lt(Y,64),25+2*N,lum(X,Y))':cb='cb(X,Y)':cr='cr(X,Y)',trim=start={2*i}:duration=2,setpts=PTS-STARTPTS","-pix_fmt","yuv420p",'-c:v',*codec.split(),
            '-g','25','-an','-f','dash','-seg_duration','1','-use_timeline','0',
            '-init_seg_name',name+'.mp4','-media_seg_name',name+'-$Number$.m4s',name+'.mpd'],check=True)
ns='urn:mpeg:dash:schema:mpd:2011'
ET.register_namespace('',ns)
def make(pair):
    playlist='#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n'
    for i,key in enumerate(pair):
        name=f'{key}{i}'
        doc=ET.parse(name+'.mpd')
        period=doc.find('{*}Period')
        period.attrib.update(id=str(i),start=f'PT{2*i}S',duration='PT2S')
        if i==0:
            root=doc
            root.getroot().set('mediaPresentationDuration','PT4S')
        else:
            root.getroot().append(period)
            playlist+='#EXT-X-DISCONTINUITY\n'
        playlist+=f'#EXT-X-MAP:URI="{name}.mp4"\n'
        for j in [1,2]: playlist+=f'#EXTINF:1.0,\n{name}-{j}.m4s\n'
    root.write(pair+'.mpd',encoding='utf-8',xml_declaration=True)
    Path(pair+'.m3u8').write_text(playlist+'#EXT-X-ENDLIST\n')
def play(path,rate):
    p=Gst.ElementFactory.make('playbin3')
    p.props.uri=f'http://127.0.0.1:{server.server_port}/{path}'
    sink=Gst.ElementFactory.make('fakesink')
    sink.props.sync=True
    sink.props.signal_handoffs=True
    frames=[]
    sink.connect('handoff',lambda s,b,pad:frames.append((time.monotonic(),b.pts,b.extract_dup(0,1)[0])))
    p.set_property('video-sink',sink)
    bus=p.get_bus()
    if rate!=1:
        p.set_state(Gst.State.PAUSED)
        state=p.get_state(5*Gst.SECOND)
        if state[1]!=Gst.State.PAUSED or not p.seek(rate,Gst.Format.TIME,Gst.SeekFlags.FLUSH|Gst.SeekFlags.ACCURATE,Gst.SeekType.SET,0,Gst.SeekType.NONE,-1):
            print(path,rate,"preroll/seek failed",flush=True)
            p.set_state(Gst.State.NULL)
            return
    p.set_state(Gst.State.PLAYING)
    msg=bus.timed_pop_filtered(9*Gst.SECOND,Gst.MessageType.ERROR|Gst.MessageType.EOS)
    status='timeout' if not msg else 'EOS' if msg.type==Gst.MessageType.EOS else str(msg.parse_error()[0])
    p.set_state(Gst.State.NULL)
    gaps=[round(1000*(b[0]-a[0])) for a,b in zip(frames,frames[1:])]
    errors=sum(abs(f[2]-(25+2*i))>3 for i,f in enumerate(frames))
    print(path,rate,'marker errors',errors,'span',round(frames[-1][0]-frames[0][0],3) if frames else None,status,len(frames),'frames, gap ms at 50/51',gaps[49:50],'max',max(gaps,default=None),flush=True)
for pair in ['hh','aa','ah','ha']:
    make(pair)
    for ext in ['mpd','m3u8']:
        for rate in [1.0,1.5]: play(pair+'.'+ext,rate)
server.shutdown()
