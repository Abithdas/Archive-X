"""One flag the application sets when it begins to stop, for long background loops that run in worker threads (a thread cannot be cancelled): they check it between items and end."""
import threading

STOPPING = threading.Event()
