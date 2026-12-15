import pathlib
import sys

text = pathlib.Path(sys.argv[1]).read_text(errors="replace")
text = text[-18000:]
text = text.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")
print(f"::error title=Command output::{text}")
