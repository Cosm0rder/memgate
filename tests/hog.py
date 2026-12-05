import sys, time
mb = int(sys.argv[1]); secs = float(sys.argv[2])
b = bytearray(mb * 1024 * 1024)
for i in range(0, len(b), 1024 * 1024):
    b[i] = 1
print(f"hog holding {mb} MiB for {secs}s", flush=True)
time.sleep(secs)
print("hog done", flush=True)
