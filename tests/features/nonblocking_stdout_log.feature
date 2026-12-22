# SPDX-License-Identifier: MIT
Feature: Logging never waits for the process's stdout reader
  A service's stdout is a pipe read by another process. When that reader pauses,
  the threads that log carry on, what cannot be queued is dropped and counted by
  class, and what was queued is written out before the process exits.

  @state:happy
  Scenario: A stalled reader does not block the threads that log
    Given a service logging to a stdout nobody is reading
    When it logs 25000 ordinary lines
    Then every log call has returned with stdout still unread

  @state:happy
  Scenario: Ordinary lines cannot take the room kept for WARN and audit lines
    Given a service whose stalled stdout overflowed with 25000 ordinary, 1 WARN and 1 audit lines
    When the service shuts down and its reader resumes
    Then stdout carries the ordinary lines in order and says lines were dropped
    And log.stdout.dropped at the collector is above zero for "other"
    And log.stdout.dropped at the collector is zero for "warn_or_error"
    And log.stdout.dropped at the collector is zero for "audit"
    And the lines of each class on stdout or counted dropped cover every line logged

  @state:error
  Scenario: Dropped lines are counted by class
    Given a service whose stalled stdout overflowed with 25000 ordinary, 5000 WARN and 5000 audit lines
    When the service shuts down and its reader resumes
    Then log.stdout.dropped at the collector is above zero for "other"
    And log.stdout.dropped at the collector is above zero for "warn_or_error"
    And log.stdout.dropped at the collector is above zero for "audit"
    And the lines of each class on stdout or counted dropped cover every line logged

  @state:happy
  Scenario Outline: Queued lines reach stdout before the process exits
    Given a service with 5000 lines queued behind a stdout nobody is reading
    When the service <exit> and its reader resumes
    Then the exit waited for the reader
    And all 5000 lines are on stdout

    Examples:
      | exit                |
      | shuts down          |
      | drops its telemetry |

  @state:error
  Scenario Outline: Exit stays bounded when the reader never resumes
    Given a service with a 300 ms shutdown timeout and 5000 lines queued behind a stdout nobody is reading
    When the service <exit> while its reader stays stalled
    Then stderr says how many lines were not written

    Examples:
      | exit                |
      | shuts down          |
      | drops its telemetry |
