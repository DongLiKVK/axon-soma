import asyncio, sys
from circuit_breaker import CircuitBreaker, CircuitOpenError

async def main():
    t = [0.0]
    cb = CircuitBreaker(failure_threshold=2, recovery_timeout=5.0, half_open_probes=1, clock=lambda: t[0])

    async def fail():
        raise ValueError("nope")
    async def ok():
        return "yes"

    for _ in range(2):
        try: await cb.call(fail)
        except ValueError: pass
    assert cb.state == "OPEN"

    try:
        await cb.call(ok)
        sys.exit("expected CircuitOpenError")
    except CircuitOpenError:
        pass

    t[0] = 6.0
    try:
        await cb.call(fail)
    except ValueError:
        pass
    assert cb.state == "OPEN"

    t[0] = 12.0
    assert await cb.call(ok) == "yes"
    assert cb.state == "CLOSED"

asyncio.run(main())
print("OK")
