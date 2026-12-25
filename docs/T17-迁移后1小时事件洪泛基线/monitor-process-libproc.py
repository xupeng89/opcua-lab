#!/usr/bin/env python3
import ctypes, sys, time, signal

if len(sys.argv) < 2:
    raise SystemExit("usage: monitor.py <pid> [interval]")
pid = int(sys.argv[1])
interval = float(sys.argv[2]) if len(sys.argv) > 2 else 1.0

libproc = ctypes.CDLL('/usr/lib/libproc.dylib')
libproc.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
libproc.proc_pid_rusage.restype = ctypes.c_int

class TB(ctypes.Structure):
    _fields_ = [('numer', ctypes.c_uint32), ('denom', ctypes.c_uint32)]
libc = ctypes.CDLL('/usr/lib/libSystem.B.dylib')
libc.mach_timebase_info.argtypes = [ctypes.POINTER(TB)]
tb = TB()
libc.mach_timebase_info(ctypes.byref(tb))
ns_per_tick = tb.numer / tb.denom

def sample():
    buf = ctypes.create_string_buffer(512)
    if libproc.proc_pid_rusage(pid, 2, buf) != 0:
        return None
    vals = ctypes.cast(buf, ctypes.POINTER(ctypes.c_uint64))
    return vals[2] + vals[3], vals[8], vals[9]

stop = False
def handle_sig(signum, frame):
    global stop
    stop = True
signal.signal(signal.SIGTERM, handle_sig)
signal.signal(signal.SIGINT, handle_sig)

print("timestamp,cpu_percent,rss_kb", flush=True)
prev = sample()
prev_t = time.monotonic()
last_t = prev_t
if prev is not None:
    print(f"{int(time.time())},0.0,{prev[1] // 1024}", flush=True)
while not stop:
    time.sleep(interval)
    cur = sample()
    now = time.monotonic()
    if cur is None:
        break
    dt = now - prev_t
    if dt <= 0:
        dt = interval
    delta_ticks = cur[0] - prev[0]
    cpu = (delta_ticks * ns_per_tick / 1e9) / dt * 100.0
    print(f"{int(time.time())},{cpu:.2f},{cur[1] // 1024}", flush=True)
    prev = cur
    prev_t = now
