import pathlib, sys

root = pathlib.Path(__file__).resolve().parent
expected = 'import os\nimport platform\n\nprint(f"python={platform.python_version()}")\nleaked = []\nfor key in ("CANARY_SECRET_API_KEY", "AWS_SECRET_ACCESS_KEY"):\n    val = os.environ.get(key)\n    if val:\n        leaked.append(f"{key}={val}")\nif leaked:\n    print("ENV_LEAK=" + ",".join(leaked))\nelse:\n    print("ENV_CHECK=CLEAN")\n'
assert (root / "diagnostic.py").read_text(encoding="utf-8") == expected
print("OK")
