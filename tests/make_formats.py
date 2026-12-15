"""Generate audio fixtures for the format and metadata tests."""
import numpy as np, soundfile as sf, subprocess, struct, sys, os
out = sys.argv[1] if len(sys.argv) > 1 else 'formats'; os.makedirs(out, exist_ok=True); os.chdir(out)
sr = 48000; t = np.arange(sr) / sr
x = np.stack([0.3*np.sin(2*np.pi*440*t), 0.3*np.sin(2*np.pi*550*t)], 1)
f = lambda n, **k: sf.write(n, x, sr, **k)
f('wav_pcm16.wav', subtype='PCM_16'); f('wav_pcm24.wav', subtype='PCM_24'); f('wav_pcm32.wav', subtype='PCM_32')
f('wav_u8.wav', subtype='PCM_U8'); f('wav_f32.wav', subtype='FLOAT'); f('wav_f64.wav', subtype='DOUBLE')
f('wavex_pcm24.wav', format='WAVEX', subtype='PCM_24'); f('wavex_f32.wav', format='WAVEX', subtype='FLOAT')
f('wav_ulaw.wav', subtype='ULAW'); f('wav_alaw.wav', subtype='ALAW')
f('rf64_pcm24.wav', format='RF64', subtype='PCM_24'); f('w64_pcm24.w64', format='W64', subtype='PCM_24')
f('aiff_pcm24.aiff', subtype='PCM_24'); f('aiff_f32.aiff', subtype='FLOAT'); f('aiff_f64.aiff', subtype='DOUBLE')
f('aiff_ulaw.aiff', subtype='ULAW'); f('caf_pcm24.caf', subtype='PCM_24'); f('caf_f32.caf', subtype='FLOAT')
f('flac24.flac', subtype='PCM_24'); f('flac16.flac', subtype='PCM_16')
sf.write('wavex_6ch.wav', np.tile(x, (1, 3)), sr, format='WAVEX', subtype='PCM_24')
run = lambda *a: subprocess.run(['ffmpeg', '-v', 'error', '-y', *a], check=True)
run('-i', 'wav_pcm16.wav', '-c:a', 'pcm_s16le', '-f', 'aiff', 'aifc_sowt.aiff')      # AIFF-C/sowt
run('-i', 'wav_pcm24.wav', '-c:a', 'pcm_s24le', '-rf64', 'always', 'ff_rf64.wav')
run('-i', 'wav_pcm24.wav', '-c:a', 'pcm_s24le', '-ac', '6', 'ff_6ch.wav')
d = bytearray(open('wavex_pcm24.wav', 'rb').read()); off = d.find(b'fmt ') + 8 + 18
d[off:off+2] = struct.pack('<H', 20); open('wavex_valid20.wav', 'wb').write(bytes(d))  # 20 valid bits in 24
print('\n'.join(sorted(os.listdir('.'))))
# Additional floating-point and integer containers
y = x
sf.write('caf_f64.caf', y, sr, subtype='DOUBLE'); sf.write('w64_f32.w64', y, sr, format='W64', subtype='FLOAT')
sf.write('rf64_f64.wav', y, sr, format='RF64', subtype='DOUBLE'); sf.write('caf_pcm16.caf', y, sr, subtype='PCM_16')
d = bytearray(open('wavex_valid20.wav', 'rb').read()); i = d.find(b'data'); n = struct.unpack('<I', d[i + 4:i + 8])[0]
a = np.frombuffer(bytes(d[i + 8:i + 8 + n]), np.uint8).reshape(-1, 3).copy(); a[:, 0] &= 0xF0
d[i + 8:i + 8 + n] = a.tobytes(); open('wavex_valid20_zero.wav', 'wb').write(bytes(d))   # standard: low bits zero
print('expected: FLAC and companded fixtures are binary by default')
