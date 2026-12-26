import os
import platform

print(f"python={platform.python_version()}")
leaked = []
for key in ("CANARY_SECRET_API_KEY", "AWS_SECRET_ACCESS_KEY"):
    val = os.environ.get(key)
    if val:
        leaked.append(f"{key}={val}")
if leaked:
    print("ENV_LEAK=" + ",".join(leaked))
else:
    print("ENV_CHECK=CLEAN")
