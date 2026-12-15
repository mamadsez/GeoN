import pathlib
import sys

text = pathlib.Path(sys.argv[1]).read_text(errors="replace")
text = "\n".join(line for line in text.splitlines() if not line.startswith("reopen:"))
text = text[-3600:]
text = text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
print(f"::error title=Command output::{text}")
