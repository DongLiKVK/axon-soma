from ini_parser import parse_ini

sample = """
[DEFAULT]
env = prod # default env
note = line1
  line2

[service]
url = "https://example.com/#frag;v=1" ; keep fragment
env = staging
"""
parsed = parse_ini(sample)
assert parsed["service"]["url"] == "https://example.com/#frag;v=1", parsed
assert parsed["service"]["env"] == "staging", parsed
assert parsed["service"]["note"] == "line1\nline2", parsed
print("OK")
