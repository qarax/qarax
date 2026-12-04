from enum import StrEnum


class FileKind(StrEnum):
    DIRECTORY = "directory"
    FILE = "file"
    OTHER = "other"

    def __str__(self) -> str:
        return str(self.value)
