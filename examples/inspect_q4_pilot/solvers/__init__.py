"""Three tricky Q4 literature-discovery theories implemented as Inspect AI solvers."""
from .pasa_agent import pasa_search_reflect_solver
from .robotanalyst import robotanalyst_screening_solver
from .surveyx_repair import surveyx_provenance_repair_solver

__all__ = [
    "pasa_search_reflect_solver",
    "robotanalyst_screening_solver",
    "surveyx_provenance_repair_solver",
]
