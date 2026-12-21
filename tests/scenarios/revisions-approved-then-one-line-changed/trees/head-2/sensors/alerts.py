from dataclasses import dataclass


@dataclass(frozen=True)
class Reading:
    sensor: str
    celsius: float
    humidity: float


def alerts(readings: list[Reading], max_celsius: float, max_humidity: float) -> list[str]:
    found = []
    for reading in readings:
        if reading.celsius > max_celsius:
            found.append(f"{reading.sensor}: {reading.celsius:.1f} °C")
        if reading.humidity >= max_humidity:
            found.append(f"{reading.sensor}: {reading.humidity:.0f} % humidity")
    return found
