FROM python:3.12-slim
WORKDIR /srv
COPY server.py /srv/server.py
COPY site /srv/site/
USER 65534:65534
EXPOSE 8080
CMD ["python", "-IB", "/srv/server.py"]
