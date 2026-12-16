import io
import sys
import tarfile

source = sys.argv[1]
target = source + ".tmp"
with tarfile.open(source, "r:gz") as src, tarfile.open(target, "w:gz") as dst:
    for member in src.getmembers():
        data = src.extractfile(member).read() if member.isfile() else None
        info = tarfile.TarInfo(member.name)
        info.size = len(data) if data is not None else 0
        info.mode = 0o755 if member.name.endswith("/bin/hibo") else member.mode
        info.mtime = member.mtime
        info.uid = 0
        info.gid = 0
        info.uname = ""
        info.gname = ""
        if data is not None:
            dst.addfile(info, io.BytesIO(data))
        else:
            dst.addfile(info)
import os
os.replace(target, source)
print("fixed", source)
