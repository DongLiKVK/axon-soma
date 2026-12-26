def parse_semver(s: str) -> tuple:
    raise NotImplementedError


def compare_semver(a: str, b: str) -> int:
    raise NotImplementedError


def matches_range(version: str, spec: str) -> bool:
    raise NotImplementedError
