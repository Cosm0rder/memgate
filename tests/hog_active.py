import sys, time
mb = int(sys.argv[1]); secs = float(sys.argv[2])
b = bytearray(mb * 1024 * 1024)
step = 1024 * 1024
for i in range(0, len(b), step):
    b[i] = 1
print(f"active hog holding {mb} MiB for {secs}s", flush=True)
deadline = time.time() + secs
i = 0
while time.time() < deadline:
    b[i] = (b[i] + 1) % 251
    i = (i + step) % len(b)
    if i == 0:
        time.sleep(0.01)
print("active hog done", flush=True)
