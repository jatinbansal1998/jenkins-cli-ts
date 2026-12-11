ARG JENKINS_BASE_IMAGE=jenkins/jenkins:lts-jdk21@sha256:f4f65e6cd1405cd889b7f5ac33f9d5cdc2a099de6b87fe8a3933b9c5d53d1d02
FROM ${JENKINS_BASE_IMAGE}

COPY --chown=jenkins:jenkins plugins.txt /usr/share/jenkins/ref/plugins.txt
RUN jenkins-plugin-cli --plugin-file /usr/share/jenkins/ref/plugins.txt
USER root
RUN git config --system --add safe.directory /run/jenkins-cli-integration/demo-app.git
RUN git config --system --add safe.directory /run/jenkins-cli-integration/decoy-app.git
RUN git config --system --add safe.directory /run/jenkins-cli-integration/pipeline-definitions.git
RUN git config --system --add safe.directory /run/jenkins-cli-integration/backend-api.git
RUN git config --system --add safe.directory /run/jenkins-cli-integration/release-infra.git
RUN git config --system --add safe.directory /run/jenkins-cli-integration/release-service.git
USER jenkins
# The controller stops itself (and --rm removes it) even when the harness is
# killed before it can clean up. Longer than any bounded integration run.
ENTRYPOINT ["/usr/bin/tini", "--", "timeout", "-k", "10s", "60m", "/usr/local/bin/jenkins.sh"]
