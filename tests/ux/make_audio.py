import numpy as np, wave, sys, os
OUT = sys.argv[1] if len(sys.argv) > 1 else '.'
os.makedirs(OUT, exist_ok=True)
def w(path, x):
    x = np.clip(x, -1, 1); i = (x*(2**23-1)).astype(np.int32)
    b = bytearray()
    for v in i.reshape(-1): b += int(v).to_bytes(4,'little',signed=True)[:3]
    with wave.open(path,'wb') as f:
        f.setnchannels(2); f.setsampwidth(3); f.setframerate(48000); f.writeframes(bytes(b))
rng=np.random.default_rng(1); n=48000*8; t=np.arange(n)/48000
base=np.stack([0.3*np.sin(2*np.pi*220*t)+0.05*rng.standard_normal(n), 0.3*np.sin(2*np.pi*330*t)+0.05*rng.standard_normal(n)],1)
w(OUT+'/mix_v1.wav', base); w(OUT+'/mix_v2.wav', base*np.linspace(1,0.5,n)[:,None]); w(OUT+'/mix_v3.wav', np.tanh(2*base))
w(OUT+'/bass.wav', base[:, ::-1]*0.7)
