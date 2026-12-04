"""Record launchctl's native missing-service and missing-domain diagnostics."""

import json
import os
import subprocess


uid = os.getuid()
label = "gg.zevs.zynk.r3-absence-probe"
for target in (f"user/{uid}/{label}", f"gui/{uid}/{label}", f"gui/2147483647/{label}"):
    result = subprocess.run(
        ["/bin/launchctl", "print", target], capture_output=True, text=True,
        timeout=5, check=False,
    )
    print(json.dumps({
        "target": target, "rc": result.returncode,
        "stdout": result.stdout, "stderr": result.stderr,
    }), flush=True)
