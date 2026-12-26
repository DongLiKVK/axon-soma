import asyncio


class AsyncJob:
    def __init__(self) -> None:
        self.state = "pending"
        self.result = None

    def transition(self, target: str) -> None:
        self.state = target

    async def run(self, coro, timeout: float | None = None):
        self.transition("running")
        self.result = await coro
        self.transition("completed")
        return self.result
