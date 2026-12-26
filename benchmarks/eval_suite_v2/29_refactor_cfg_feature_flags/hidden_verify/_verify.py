from flags.router import route_variant

assert route_variant("dark_mode") == "on"
assert route_variant("dark_mode", env={"FLAG_DARK_MODE": "0"}) == "off"
assert route_variant("new_engine", env={"FLAG_NEW_ENGINE": "true"}) == "on"
assert route_variant("new_engine", env={"FLAG_NEW_ENGINE": "false"}) == "off"
vals = {route_variant("new_engine", user_id=f"u{i}") for i in range(40)}
assert vals == {"on", "off"}, vals
print("OK")
