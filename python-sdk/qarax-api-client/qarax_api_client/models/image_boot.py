from enum import StrEnum


class ImageBoot(StrEnum):
    EROFS = "erofs"
    OVERLAYBD = "overlaybd"

    def __str__(self) -> str:
        return str(self.value)
