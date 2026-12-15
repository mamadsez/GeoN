import pathlib
import sys

text = pathlib.Path(sys.argv[1]).read_text(errors="replace")
text = "\n".join(line for line in text.splitlines() if not line.startswith("reopen:"))
text = text[-28800:]
chunks = [text[i : i + 3600] for i in range(0, len(text), 3600)]
for index, chunk in enumerate(chunks, 1):
    chunk = chunk.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
    print(f"::error title=Command output {index:02d}/{len(chunks):02d}::{chunk}")
